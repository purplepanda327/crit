//! Moves one agent chat to a paired device. `pack` reads the chat and the files that belong
//! to it from this device's store. `unpack` installs such a package for a folder of this
//! device, with the sender's paths rewritten to it. A package is flat, as one Git tree holds
//! it: `meta.json`, and each file under its index in `Meta::files`.
use crate::native_chat::is_uuid;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

const META: &str = "meta.json";
const VERSION: u32 = 1;
/// The most bytes one packed chat may hold.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
/// The most files one packed chat may hold.
const MAX_FILES: usize = 16384;
const INVALID: &str = "This chat package is damaged or was not made by Crit";
const TOO_LARGE: &str = "This chat is too large to move";
pub(crate) const OPENCODE_MOVE_UNSUPPORTED: &str = "OpenCode chats cannot be moved yet";

/// Reads the chat `resume` of a `kind` pane whose agent was launched in `cwd`, for another device.
pub fn pack(kind: &str, resume: &str, cwd: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    pack_in(&Store::locate(kind, cwd)?, resume, cwd)
}

/// Checks the package layout and the agent named by a linked chat checkpoint before storage.
pub(crate) fn validate_checkpoint(files: &[(String, Vec<u8>)], kind: &str) -> Result<()> {
    let package = Package::open(files)?;
    ensure!(package.meta.kind == kind, INVALID);
    validate_layout(&package)
}

/// Installs a packed chat for a pane that will run `kind`'s agent in `cwd` on this device.
/// Returns the identity to resume it with.
pub fn unpack(files: &[(String, Vec<u8>)], cwd: &Path) -> Result<String> {
    let package = Package::open(files)?;
    unpack_in(&Store::locate(&package.meta.kind, cwd)?, &package, cwd)
}

/// What a package says about itself. `unpack` gets nothing else from the sender.
#[derive(Serialize, Deserialize)]
struct Meta {
    version: u32,
    kind: String,
    /// The chat's identity in its agent: a UUID, or an OMP session ID.
    id: String,
    /// Each way the sender's transcripts may spell the folder its agent ran in.
    cwd: Vec<String>,
    /// The folder of the sender's store that held the chat, which the chat may name.
    store: Option<String>,
    /// Each packed file's path in its agent's layout. Its entry is named by its index here.
    files: Vec<String>,
}

/// Where one agent keeps its chats on this device.
enum Store {
    /// Claude Code's `projects` folder, and the project folder name its environment fixes.
    Claude {
        projects: PathBuf,
        project: Option<String>,
    },
    /// Codex's home and the thread index beside its rollouts.
    Codex { home: PathBuf, index: PathBuf },
    /// Gemini CLI's `.gemini` folder.
    Gemini { root: PathBuf },
    /// OMP's session and blob folders, and the folders it names session folders after.
    Omp {
        sessions: PathBuf,
        blobs: PathBuf,
        home: PathBuf,
        tmp: PathBuf,
    },
}

impl Store {
    fn kind(&self) -> &'static str {
        match self {
            Self::Claude { .. } => "claude",
            Self::Codex { .. } => "codex",
            Self::Gemini { .. } => "gemini",
            Self::Omp { .. } => "omp",
        }
    }

    /// The store of `kind`'s agent for a pane in `cwd`, from the environment that agent reads.
    fn locate(kind: &str, cwd: &Path) -> Result<Self> {
        let set = |name: &str| {
            env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = || set("HOME").context("HOME is not set");
        Ok(match kind {
            "claude" => {
                let configured = set("CLAUDE_CONFIG_DIR");
                // Claude Code honors a project folder name only beside its own config folder.
                let project = configured
                    .as_ref()
                    .and_then(|_| env::var("CLAUDE_CODE_PROJECT_DIR_NAME").ok())
                    .filter(|name| {
                        (1..=64).contains(&name.len())
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    });
                let root = match configured {
                    Some(root) => cwd.join(root),
                    None => home()?.join(".claude"),
                };
                Self::Claude {
                    projects: root.join("projects"),
                    project,
                }
            }
            "codex" => {
                let home = match set("CODEX_HOME") {
                    Some(home) => home,
                    None => home()?.join(".codex"),
                };
                Self::Codex {
                    index: codex_index(&home, cwd),
                    home,
                }
            }
            "gemini" => {
                let mut root = match set("GEMINI_CLI_HOME") {
                    Some(home) => home,
                    None => home()?,
                };
                if env::var_os("SANDBOX").as_deref() == Some("sandbox-exec".as_ref()) {
                    root.push(".cache");
                }
                Self::Gemini {
                    root: root.join(".gemini"),
                }
            }
            "omp" => {
                let home = home()?;
                // `OMP_PROFILE` decides even when empty; an invalid profile stops OMP itself.
                let profile = env::var("OMP_PROFILE")
                    .or_else(|_| env::var("PI_PROFILE"))
                    .ok()
                    .map(|profile| profile.trim().to_owned())
                    .filter(|profile| {
                        profile != "default"
                            && !profile.ends_with('.')
                            && (1..=64).contains(&profile.len())
                            && profile.starts_with(|c: char| c.is_ascii_alphanumeric())
                            && profile.bytes().all(|b| {
                                b.is_ascii_lowercase()
                                    || b.is_ascii_digit()
                                    || matches!(b, b'.' | b'_' | b'-')
                            })
                    });
                let within = |root: PathBuf| match &profile {
                    Some(profile) => root.join("profiles").join(profile),
                    None => root,
                };
                let standard =
                    within(home.join(set("PI_CONFIG_DIR").unwrap_or(".omp".into()))).join("agent");
                let agent = match set("PI_CODING_AGENT_DIR") {
                    Some(agent) if profile.is_none() => cwd.join(agent),
                    _ => standard.clone(),
                };
                // OMP keeps its data under XDG only once its folder exists there.
                let data = set("XDG_DATA_HOME")
                    .filter(|_| agent == standard)
                    .map(|data| within(data.join("omp")))
                    .filter(|data| data.exists())
                    .unwrap_or(agent);
                Self::Omp {
                    sessions: data.join("sessions"),
                    blobs: data.join("blobs"),
                    home,
                    tmp: env::temp_dir(),
                }
            }
            "opencode" => bail!(OPENCODE_MOVE_UNSUPPORTED),
            _ => bail!("Chats of this agent cannot be moved"),
        })
    }
}

/// One chat as its store holds it.
struct Chat {
    id: String,
    /// The folder that held it, when a transcript may name that folder.
    store: Option<String>,
    /// Each file with its path in the agent's layout; the transcript comes first.
    files: Vec<(String, Vec<u8>)>,
}

fn pack_in(store: &Store, resume: &str, cwd: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let folders = spellings(cwd)?;
    let mut budget = MAX_BYTES;
    let chat = match store {
        Store::Claude { projects, project } => {
            pack_claude(projects, project.as_deref(), resume, &folders, &mut budget)?
        }
        Store::Codex { home, .. } => pack_codex(home, resume, &mut budget)?,
        Store::Gemini { root } => pack_gemini(root, resume, &folders[0])?,
        Store::Omp { blobs, .. } => pack_omp(blobs, resume, &mut budget)?,
    };
    ensure!(chat.files.len() <= MAX_FILES, TOO_LARGE);
    let (paths, data): (Vec<_>, Vec<_>) = chat.files.into_iter().unzip();
    let meta = Meta {
        version: VERSION,
        kind: store.kind().into(),
        id: chat.id,
        cwd: folders,
        store: chat.store,
        files: paths,
    };
    let mut packed = vec![(META.to_owned(), serde_json::to_vec(&meta)?)];
    packed.extend(
        data.into_iter()
            .enumerate()
            .map(|(index, data)| (index.to_string(), data)),
    );
    Ok(packed)
}

/// All package-level checks run before acknowledging a checkpoint or touching a native store.
fn validate_layout(package: &Package<'_>) -> Result<()> {
    match package.meta.kind.as_str() {
        "claude" => {
            let id = &package.meta.id;
            let transcript = format!("{id}.jsonl");
            ensure!(
                is_uuid(id)
                    && package
                        .files()
                        .enumerate()
                        .all(|(index, (path, _))| match index {
                            0 => path == transcript,
                            _ => path
                                .strip_prefix(id.as_str())
                                .is_some_and(|rest| rest.starts_with('/')),
                        })
                    && !package.data.is_empty(),
                INVALID
            );
        }
        "codex" => {
            let id = &package.meta.id;
            let mut files = package.files();
            let (Some((path, _)), None) = (files.next(), files.next()) else {
                bail!(INVALID);
            };
            let mut parts = path.split('/');
            let mut date = |digits| {
                parts.next().is_some_and(|part| {
                    part.len() == digits && part.bytes().all(|b| b.is_ascii_digit())
                })
            };
            ensure!(
                is_uuid(id)
                    && date(4)
                    && date(2)
                    && date(2)
                    && parts
                        .next()
                        .is_some_and(|name| rollout_thread(name) == Some(id.as_str()))
                    && parts.next().is_none()
                    && path.bytes().all(
                        |b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-')
                    ),
                INVALID
            );
        }
        "gemini" => {
            let id = &package.meta.id;
            let mut files = package.files();
            let (Some((name, data)), None) = (files.next(), files.next()) else {
                bail!(INVALID);
            };
            ensure!(
                is_uuid(id)
                    && !name.contains('/')
                    && gemini_named(name, id)
                    && gemini_holds(data, id),
                INVALID
            );
        }
        "omp" => {
            let mut files = package.files();
            let (session, data) = files.next().context(INVALID)?;
            let name = session.strip_prefix("sessions/").context(INVALID)?;
            let stem = name.strip_suffix(".jsonl").context(INVALID)?;
            ensure!(
                !name.contains('/') && omp_session(data).as_ref() == Some(&package.meta.id),
                INVALID
            );
            let beside = format!("sessions/{stem}/");
            for (path, data) in files {
                ensure!(
                    match path.strip_prefix("blobs/") {
                        Some(hash) => is_blob(hash) && hex(Sha256::digest(data)) == hash,
                        None => path.starts_with(&beside),
                    },
                    INVALID
                );
            }
        }
        _ => bail!(INVALID),
    }
    Ok(())
}

fn unpack_in(store: &Store, package: &Package<'_>, cwd: &Path) -> Result<String> {
    ensure!(package.meta.kind == store.kind(), INVALID);
    validate_layout(package)?;
    let folder = cwd
        .canonicalize()
        .with_context(|| format!("{} is not a folder on this device", cwd.display()))?;
    // Such a path would need another spelling at each depth of JSON nested in a transcript.
    let here = folder
        .to_str()
        .filter(|path| {
            !path
                .bytes()
                .any(|b| b < 0x20 || matches!(b, b'"' | b'\\' | 0x7f))
        })
        .context(
            "Chats cannot be moved into a folder whose path has quotes, backslashes, \
             control characters or invalid UTF-8",
        )?;
    match store {
        Store::Claude { projects, project } => {
            unpack_claude(projects, project.as_deref(), package, here)
        }
        Store::Codex { home, index } => unpack_codex(home, index, package, here),
        Store::Gemini { root } => unpack_gemini(root, package, here),
        Store::Omp {
            sessions,
            blobs,
            home,
            tmp,
        } => {
            let dir = sessions.join(omp_folder(here, home, tmp));
            unpack_omp(&dir, blobs, package, here)
        }
    }
}

/// A package whose names, sizes and metadata passed the checks that every agent shares.
struct Package<'a> {
    meta: Meta,
    /// The packed files in the order of `Meta::files`.
    data: Vec<&'a [u8]>,
}

impl<'a> Package<'a> {
    /// Trusts nothing in `files`: they come from another device.
    fn open(files: &'a [(String, Vec<u8>)]) -> Result<Self> {
        ensure!(files.len() <= MAX_FILES + 1, TOO_LARGE);
        let mut total = 0;
        let mut named = HashMap::new();
        for (name, data) in files {
            total += data.len() as u64;
            ensure!(total <= MAX_BYTES, TOO_LARGE);
            ensure!(
                (1..=128).contains(&name.len())
                    && !name.starts_with('.')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                    && named.insert(name.as_str(), data.as_slice()).is_none(),
                INVALID
            );
        }
        let meta: Meta = named
            .get(META)
            .and_then(|meta| serde_json::from_slice(meta).ok())
            .context(INVALID)?;
        ensure!(
            meta.version == VERSION,
            "This chat was packed by another version of Crit"
        );
        let absolute =
            |path: &String| path.starts_with('/') && path.len() <= 4096 && !path.contains('\0');
        ensure!(
            meta.files.len() + 1 == files.len()
                && (1..=4).contains(&meta.cwd.len())
                && meta.cwd.iter().chain(&meta.store).all(absolute)
                && meta.files.iter().all(|path| plain(path)),
            INVALID
        );
        let data = (0..meta.files.len())
            .map(|index| named.get(index.to_string().as_str()).copied())
            .collect::<Option<Vec<_>>>()
            .context(INVALID)?;
        Ok(Self { meta, data })
    }

    /// Each packed file with its path in the agent's layout.
    fn files(&self) -> impl DoubleEndedIterator<Item = (&str, &'a [u8])> + Clone {
        self.meta
            .files
            .iter()
            .map(String::as_str)
            .zip(self.data.iter().copied())
    }

    /// Rewrites the sender's folder to `here`, and its store folder to `store`.
    fn rewriter(&self, here: &str, store: &Path) -> Rewriter {
        let folders = self.meta.cwd.iter().map(|from| (from.as_str(), here));
        Rewriter::new(folders.chain(self.meta.store.as_deref().zip(store.to_str())))
    }
}

/// Whether `path` is a relative path of plain names: it cannot leave or hide in its folder.
fn plain(path: &str) -> bool {
    path.len() <= 1024
        && path.split('/').all(|name| {
            (1..=255).contains(&name.len())
                && !name.starts_with('.')
                && !name.contains(['\0', '\\'])
        })
}

/// How transcripts may spell the folder `cwd`, resolved first: with its links resolved, as
/// given, and without the `/private` that resolving adds on macOS.
fn spellings(cwd: &Path) -> Result<Vec<String>> {
    let given = std::path::absolute(cwd)?;
    let resolved = given.canonicalize().unwrap_or_else(|_| given.clone());
    let public = resolved
        .strip_prefix("/private")
        .ok()
        .map(|rest| Path::new("/").join(rest))
        .filter(|public| public.canonicalize().is_ok_and(|same| same == resolved));
    let mut all = Vec::new();
    for path in [Some(resolved), Some(given), public].into_iter().flatten() {
        let path = path
            .into_os_string()
            .into_string()
            .ok()
            .context("The chat's folder has a path that is not valid UTF-8")?;
        if !all.contains(&path) {
            all.push(path);
        }
    }
    Ok(all)
}

/// Rewrites the sender's paths to this device's inside JSON text. Every other byte stays.
struct Rewriter {
    /// What to find and what to put there, each as a JSON string holds it. Longest first.
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Rewriter {
    /// `pairs` take an absolute path of the sender to its place here.
    fn new<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let text = |path: &str| {
            let quoted = Value::from(path).to_string().into_bytes();
            quoted[1..quoted.len() - 1].to_vec()
        };
        // `/` would match every path.
        let mut pairs: Vec<_> = pairs
            .filter(|(from, to)| from.len() > 1 && from != to)
            .map(|(from, to)| (text(from), text(to)))
            .collect();
        pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        pairs.dedup_by(|a, b| a.0 == b.0);
        Self { pairs }
    }

    /// Keeps the prefix of `protected` bytes verbatim and matches paths within its suffix.
    fn apply<'a>(&self, data: &'a [u8], protected: usize) -> Cow<'a, [u8]> {
        if self.pairs.is_empty() {
            return Cow::Borrowed(data);
        }
        let (prefix, text) = data.split_at(protected);
        let mut output = None;
        let (mut copied, mut at) = (0, 0);
        // Every path to find is absolute.
        while let Some(found) = memchr::memchr(b'/', &text[at..]) {
            let start = at + found;
            at = start + 1;
            let hit = self.pairs.iter().find(|(from, _)| {
                text[start..].starts_with(from) && whole_path(text, start, start + from.len())
            });
            if let Some((from, to)) = hit {
                let out = output.get_or_insert_with(|| {
                    let mut out = Vec::with_capacity(data.len() - from.len() + to.len());
                    out.extend_from_slice(prefix);
                    out
                });
                out.extend_from_slice(&text[copied..start]);
                out.extend_from_slice(to);
                copied = start + from.len();
                at = copied;
            }
        }
        let Some(mut out) = output else {
            return Cow::Borrowed(data);
        };
        out.extend_from_slice(&text[copied..]);
        Cow::Owned(out)
    }

    /// `data` as the receiver keeps it at `path`: only a JSON file holds JSON text.
    fn file<'a>(&self, path: &str, data: &'a [u8]) -> Cow<'a, [u8]> {
        match path.ends_with(".jsonl") || path.ends_with(".json") {
            true => self.apply(data, 0),
            false => Cow::Borrowed(data),
        }
    }
}

/// Whether `data[start..end]`, which spells a folder, is that folder or a path inside it:
/// not the start of a longer name such as `/a/project2` for `/a/proj`, and not the tail of
/// another path such as `/backup/a/proj`.
fn whole_path(data: &[u8], start: usize, end: usize) -> bool {
    let in_name = |byte: u8| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'-' | b'+' | b'@' | b'~' | b'%')
            || byte >= 0x80
    };
    let ends = match data.get(end) {
        None | Some(b'/') => true,
        // A period ends a sentence unless a name goes on after it.
        Some(b'.') => !data.get(end + 1).is_some_and(|next| in_name(*next)),
        Some(next) => !in_name(*next),
    };
    ends && match start.checked_sub(1).map(|before| data[before]) {
        None => true,
        Some(b'/') => data[..start].ends_with(b"://"),
        // The letter of a JSON escape such as `\n` belongs to no name.
        Some(b'n' | b't' | b'r' | b'b' | b'f') if start >= 2 && data[start - 2] == b'\\' => true,
        Some(before) => !in_name(before) && before != b'.',
    }
}

/// The contents of the regular file at `path`, taken from `budget`. `None` when there is no
/// such file. A link is never followed.
fn read_file(path: &Path, budget: &mut u64) -> Result<Option<Vec<u8>>> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut data = Vec::new();
    file.take(*budget + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= *budget, TOO_LARGE);
    *budget -= data.len() as u64;
    Ok(Some(data))
}

/// The regular files under `dir` by their paths within it, in order. Hidden entries, links
/// and names that `plain` refuses are left out, and so is all of a `dir` that is no folder.
fn files_under(dir: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut pending = Vec::new();
    if fs::symlink_metadata(dir).is_ok_and(|dir| dir.is_dir()) {
        pending.push(String::new());
    }
    while let Some(within) = pending.pop() {
        for entry in fs::read_dir(dir.join(&within))? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = match within.is_empty() {
                true => name,
                false => format!("{within}/{name}"),
            };
            if !plain(&path) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                found.push(path);
            }
        }
        ensure!(found.len() <= MAX_FILES, TOO_LARGE);
    }
    found.sort();
    Ok(found)
}

/// Puts `data` at `path` in one step, replacing a file there. Folders it has to make are the
/// owner's alone, as the file is.
fn install(path: &Path, data: &[u8]) -> Result<()> {
    let write = || -> Result<()> {
        let dir = path.parent().context("a chat file needs a folder")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(data)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    };
    write().with_context(|| format!("writing {}", path.display()))
}

/// The first JSON value in `data` as a `T`.
fn first<'a, T: Deserialize<'a>>(data: &'a [u8]) -> Option<T> {
    serde_json::Deserializer::from_slice(data)
        .into_iter()
        .next()?
        .ok()
}

fn hex(hash: impl AsRef<[u8]>) -> String {
    hash.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The folder in which Claude Code keeps the chats of a project at `cwd`: each UTF-16 unit
/// that is no ASCII letter or digit becomes `-`, and past 200 units the rest gives way to a
/// hash of the whole path. Claude Code names it after the path in Unicode's composed form.
fn claude_project(cwd: &str) -> String {
    let mut name: String = cwd
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    if name.len() > 200 {
        let hash = cwd.encode_utf16().fold(0i32, |hash, unit| {
            hash.wrapping_mul(31).wrapping_add(i32::from(unit))
        });
        let mut hash = hash.unsigned_abs();
        let mut digits = Vec::new();
        loop {
            digits.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(hash % 36) as usize]);
            hash /= 36;
            if hash == 0 {
                break;
            }
        }
        name.truncate(200);
        name.push('-');
        name.extend(digits.iter().rev().map(|digit| char::from(*digit)));
    }
    name
}

fn pack_claude(
    projects: &Path,
    project: Option<&str>,
    id: &str,
    folders: &[String],
    budget: &mut u64,
) -> Result<Chat> {
    ensure!(is_uuid(id), "invalid Claude Code session UUID");
    let transcript = format!("{id}.jsonl");
    let mut named = project
        .map(str::to_owned)
        .into_iter()
        .chain(folders.iter().map(|folder| claude_project(folder)))
        .map(|name| projects.join(name));
    let mut dir = named.find(|dir| dir.join(&transcript).is_file());
    if dir.is_none() {
        // Claude Code resumes a chat from any folder and keeps writing where the chat began.
        let mut newest = None;
        for entry in fs::read_dir(projects).into_iter().flatten() {
            let found = entry?.path();
            let Ok(written) =
                fs::metadata(found.join(&transcript)).and_then(|file| file.modified())
            else {
                continue;
            };
            if newest.as_ref().is_none_or(|(latest, _)| written > *latest) {
                newest = Some((written, found));
            }
        }
        dir = newest.map(|(_, found)| found);
    }
    let found = match &dir {
        Some(dir) => read_file(&dir.join(&transcript), budget)?
            .filter(|data| !data.is_empty())
            .map(|data| (dir, data)),
        None => None,
    };
    let (dir, data) = found.context("This Claude Code chat was not found on this device")?;
    let mut files = vec![(transcript, data)];
    // Subagent transcripts and saved tool output sit in a folder named for the chat.
    for path in files_under(&dir.join(id))? {
        if let Some(data) = read_file(&dir.join(id).join(&path), budget)? {
            files.push((format!("{id}/{path}"), data));
        }
    }
    Ok(Chat {
        id: id.to_owned(),
        store: dir.to_str().map(str::to_owned),
        files,
    })
}

fn unpack_claude(
    projects: &Path,
    project: Option<&str>,
    package: &Package<'_>,
    here: &str,
) -> Result<String> {
    let id = &package.meta.id;
    let dir = projects.join(project.map_or_else(|| claude_project(here), str::to_owned));
    let rewriter = package.rewriter(here, &dir);
    // The transcript goes in last: only a whole chat can be resumed.
    for (path, data) in package.files().rev() {
        install(&dir.join(path), &rewriter.file(path, data))?;
    }
    Ok(id.clone())
}

/// Codex's thread index for a pane in `cwd`, where `codex_chat::open_index` looks for it.
fn codex_index(home: &Path, cwd: &Path) -> PathBuf {
    #[derive(Deserialize)]
    struct Storage {
        sqlite_home: Option<PathBuf>,
    }
    let configured = fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|config| toml::from_str::<Storage>(&config).ok())
        .and_then(|storage| storage.sqlite_home);
    let root = configured
        .map(|path| home.join(path))
        .or_else(|| {
            env::var_os("CODEX_SQLITE_HOME")
                .filter(|path| !path.is_empty())
                .map(|path| cwd.join(path))
        })
        .unwrap_or_else(|| home.to_owned());
    root.join("state_5.sqlite")
}

/// The thread a rollout file `name` belongs to. A name is `rollout-`, a 19-byte timestamp,
/// the thread UUID, in newer generations `_` and a rollout UUID, then `.jsonl`.
fn rollout_thread(name: &str) -> Option<&str> {
    let ids = name
        .strip_prefix("rollout-")?
        .strip_suffix(".jsonl")?
        .get(19..)?
        .strip_prefix('-')?;
    Some(ids.split_once('_').map_or(ids, |(thread, _)| thread))
}

/// The names in `dir` that consist of `digits` digits. None when `dir` is missing.
fn numbered(dir: &Path, digits: usize) -> Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        if let Ok(name) = entry?.file_name().into_string()
            && name.len() == digits
            && name.bytes().all(|b| b.is_ascii_digit())
        {
            names.push(name);
        }
    }
    Ok(names)
}

/// The rollout of thread `id` by its path in `sessions`, and whether Codex compressed it.
/// Reads only names, in the YYYY/MM/DD folders. A plain rollout wins over a compressed one.
fn codex_rollout(sessions: &Path, id: &str) -> Result<Option<(String, bool)>> {
    let mut compressed = None;
    for year in numbered(sessions, 4)? {
        for month in numbered(&sessions.join(&year), 2)? {
            for day in numbered(&sessions.join(&year).join(&month), 2)? {
                let folder = format!("{year}/{month}/{day}");
                for entry in fs::read_dir(sessions.join(&folder))? {
                    let entry = entry?;
                    let Ok(name) = entry.file_name().into_string() else {
                        continue;
                    };
                    let plain = name.strip_suffix(".zst").unwrap_or(&name);
                    if rollout_thread(plain) != Some(id) || !entry.file_type()?.is_file() {
                        continue;
                    }
                    if plain.len() == name.len() {
                        return Ok(Some((format!("{folder}/{name}"), false)));
                    }
                    compressed = Some((format!("{folder}/{name}"), true));
                }
            }
        }
    }
    Ok(compressed)
}

fn pack_codex(home: &Path, id: &str, budget: &mut u64) -> Result<Chat> {
    ensure!(is_uuid(id), "invalid Codex thread ID");
    let sessions = home.join("sessions");
    let found = match codex_rollout(&sessions, id)? {
        Some((_, true)) => bail!("This Codex chat is stored compressed and cannot be moved yet"),
        Some((path, false)) => read_file(&sessions.join(&path), budget)?.map(|data| (path, data)),
        None => None,
    };
    Ok(Chat {
        id: id.to_owned(),
        store: None,
        files: vec![found.context("This Codex chat was not found on this device")?],
    })
}

fn unpack_codex(home: &Path, index: &Path, package: &Package<'_>, here: &str) -> Result<String> {
    let id = &package.meta.id;
    let (path, data) = package.files().next().context(INVALID)?;
    let sessions = home.join("sessions");
    let rollout = match codex_rollout(&sessions, id)? {
        Some((_, true)) => {
            bail!("This Codex chat is stored compressed on this device and cannot be replaced yet")
        }
        Some((existing, false)) => sessions.join(existing),
        None => sessions.join(path),
    };
    // A thread the index lists keeps the folder it had here, and Crit resumes none that is
    // archived. An index that cannot be read knows nothing: the rollout names the thread.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(db) = Connection::open_with_flags(index, flags)
        && db.busy_timeout(Duration::from_secs(2)).is_ok()
        && let Ok(Some(archived)) = db
            .query_row("SELECT archived FROM threads WHERE id = ?1", [id], |row| {
                row.get::<_, bool>(0)
            })
            .optional()
    {
        ensure!(
            !archived,
            "This Codex chat is archived on this device; unarchive it before moving it here"
        );
        db.execute(
            "UPDATE threads SET cwd = ?1 WHERE id = ?2",
            [here, id.as_str()],
        )
        .context("updating Codex's chat index")?;
    }
    install(
        &rollout,
        &package.rewriter(here, &sessions).file(path, data),
    )?;
    Ok(id.clone())
}

/// How a Gemini chat file opens.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiHeader {
    session_id: String,
    kind: Option<String>,
}

/// Whether a file `name` of a Gemini chats folder can hold chat `id`. A chat's file is named
/// for its start and for the ID's first eight digits, so several chats can share that end.
fn gemini_named(name: &str, id: &str) -> bool {
    name.starts_with("session-")
        && name
            .strip_suffix('l')
            .unwrap_or(name)
            .ends_with(&format!("-{}.json", &id[..8]))
}

/// Whether the Gemini chat file `data` records chat `id`, as `gemini_chat::chat_exists`
/// tells: by the session of its first record, which is no subagent's.
fn gemini_holds(data: &[u8], id: &str) -> bool {
    first::<GeminiHeader>(data)
        .is_some_and(|header| header.session_id == id && header.kind.as_deref() != Some("subagent"))
}

/// The project folders of `root/tmp` in which `gemini_chat::exists_in` looks for the chats
/// of project `cwd`: the registered one, else each whose marker names the project, and the
/// one that older versions name by the path's hash. Also the names the registry has given.
fn gemini_projects(root: &Path, cwd: &str) -> Result<(Vec<PathBuf>, PathBuf, Vec<String>)> {
    let tmp = root.join("tmp");
    let registry = root.join("projects.json");
    let projects: Value = match fs::read(&registry) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("reading {}", registry.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(error) => return Err(error.into()),
    };
    let taken = projects["projects"]
        .as_object()
        .into_iter()
        .flat_map(|projects| projects.values())
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect();
    let mut known = Vec::new();
    if let Some(name) = projects["projects"][cwd].as_str() {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid Gemini project directory in {}",
            registry.display()
        );
        known.push(tmp.join(name));
    } else if let Ok(entries) = fs::read_dir(&tmp) {
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() && gemini_owner(&entry.path()).as_deref() == Some(cwd) {
                known.push(entry.path());
            }
        }
        known.sort();
    }
    Ok((known, tmp.join(hex(Sha256::digest(cwd))), taken))
}

/// The project that Gemini's marker in `folder` gives the folder to.
fn gemini_owner(folder: &Path) -> Option<String> {
    let owner = fs::read_to_string(folder.join(".project_root")).ok()?;
    Some(owner.trim().to_owned())
}

fn pack_gemini(root: &Path, id: &str, cwd: &str) -> Result<Chat> {
    ensure!(is_uuid(id), "invalid Gemini session UUID");
    let (mut projects, hashed, _) = gemini_projects(root, cwd)?;
    projects.push(hashed);
    for project in projects {
        let chats = project.join("chats");
        let mut names = Vec::new();
        for entry in fs::read_dir(&chats).into_iter().flatten() {
            names.extend(entry?.file_name().into_string());
        }
        names.sort();
        for name in names.into_iter().filter(|name| gemini_named(name, id)) {
            if let Some(data) = read_file(&chats.join(&name), &mut MAX_BYTES.clone())?
                && gemini_holds(&data, id)
            {
                return Ok(Chat {
                    id: id.to_owned(),
                    store: project.to_str().map(str::to_owned),
                    files: vec![(name, data)],
                });
            }
        }
    }
    bail!("This Gemini chat was not found on this device")
}

fn unpack_gemini(root: &Path, package: &Package<'_>, here: &str) -> Result<String> {
    let id = &package.meta.id;
    let (name, data) = package.files().next().context(INVALID)?;
    let (known, hashed, taken) = gemini_projects(root, here)?;
    let project = match known.into_iter().next() {
        Some(project) => project,
        None if hashed.is_dir() => hashed,
        None => gemini_claim(root, here, &taken)?,
    };
    let chat = project.join("chats").join(name);
    ensure!(
        read_file(&chat, &mut MAX_BYTES.clone())?.is_none_or(|kept| gemini_holds(&kept, id)),
        "Another Gemini chat on this device already uses this chat's file name"
    );
    let text = gemini_file(
        &package.rewriter(here, &project),
        data,
        &package.meta.cwd,
        here,
    );
    install(&chat, &text)?;
    Ok(id.clone())
}

/// Gemini records both paths and the SHA-256 hash of its project folder in a chat.
fn gemini_file<'a>(
    rewriter: &Rewriter,
    data: &'a [u8],
    folders: &[String],
    here: &str,
) -> Cow<'a, [u8]> {
    let mut text = rewriter.apply(data, 0);
    let hash = hex(Sha256::digest(here));
    for folder in folders {
        let stale = hex(Sha256::digest(folder));
        if stale == hash {
            continue;
        }
        let finder = memchr::memmem::Finder::new(stale.as_bytes());
        let mut at = 0;
        while let Some(found) = finder.find(&text[at..]) {
            let start = at + found;
            at = start + hash.len();
            text.to_mut()[start..at].copy_from_slice(hash.as_bytes());
        }
    }
    text
}

/// Makes a folder in `root/tmp` that Gemini takes for project `cwd`: named as Gemini names a
/// new project, which no other project owns in `tmp`, in `history` or by one of the `taken`
/// names of the registry, and marked as this project's.
fn gemini_claim(root: &Path, cwd: &str, taken: &[String]) -> Result<PathBuf> {
    let mut name = String::new();
    let folder = Path::new(cwd).file_name().and_then(|name| name.to_str());
    for c in folder.unwrap_or("").chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            name.push(c);
        } else if !name.is_empty() && !name.ends_with('-') {
            name.push('-');
        }
    }
    let name = match name.trim_end_matches('-') {
        "" => "project",
        name => name,
    };
    let mut counter = 0;
    loop {
        let candidate = match counter {
            0 => name.to_owned(),
            _ => format!("{name}-{counter}"),
        };
        counter += 1;
        let free = |base: &str| {
            let folder = root.join(base).join(&candidate);
            fs::symlink_metadata(&folder).is_err() || gemini_owner(&folder).as_deref() == Some(cwd)
        };
        if !taken.contains(&candidate) && free("tmp") && free("history") {
            let project = root.join("tmp").join(candidate);
            install(&project.join(".project_root"), cwd.as_bytes())?;
            return Ok(project);
        }
    }
}

/// The ID in the header of an OMP session file `data`. Current OMP puts a title slot before
/// the header.
fn omp_session(data: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Record {
        #[serde(rename = "type")]
        kind: String,
        id: Option<String>,
    }
    let mut records = serde_json::Deserializer::from_slice(data).into_iter::<Record>();
    let mut header = records.next()?.ok()?;
    if header.kind == "title" {
        header = records.next()?.ok()?;
    }
    header.id.filter(|id| {
        header.kind == "session"
            && (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

/// The folder in OMP's session folder for the chats of a project at `cwd`: named for the
/// path below the temporary folder, or else below the home folder, or else for all of it.
/// `cwd` is a resolved path.
fn omp_folder(cwd: &str, home: &Path, tmp: &Path) -> String {
    let named = |path: &str| path.replace(['/', '\\', ':'], "-");
    // OMP counts a path that begins with `..` as outside, even a name such as `..x`.
    let below = |base: &Path| {
        let base = base.canonicalize().unwrap_or_else(|_| base.to_owned());
        let rest = Path::new(cwd).strip_prefix(base).ok()?.to_str()?;
        (!rest.starts_with("..")).then(|| named(rest))
    };
    match (below(tmp), below(home)) {
        (Some(rest), _) if rest.is_empty() => "-tmp".into(),
        (Some(rest), _) => format!("-tmp-{rest}"),
        (None, Some(rest)) => format!("-{rest}"),
        (None, None) => format!("--{}--", named(cwd.strip_prefix('/').unwrap_or(cwd))),
    }
}

/// An OMP file as the receiver keeps it at `path`. The title slot that opens a session keeps
/// every byte: OMP rewrites it in place.
fn omp_file<'a>(rewriter: &Rewriter, path: &str, data: &'a [u8]) -> Cow<'a, [u8]> {
    if rewriter.pairs.is_empty()
        || !path.ends_with(".jsonl")
        || !data.starts_with(br#"{"type":"title""#)
    {
        return rewriter.file(path, data);
    }
    let slot = memchr::memchr(b'\n', data).map_or(data.len(), |end| end + 1);
    rewriter.apply(data, slot)
}

fn pack_omp(blobs: &Path, resume: &str, budget: &mut u64) -> Result<Chat> {
    const MISSING: &str = "This OMP chat was not found on this device";
    let path = Path::new(resume);
    let name = path.file_name().and_then(|name| name.to_str());
    let (Some(name), Some(dir)) = (name, path.parent()) else {
        bail!(MISSING);
    };
    let stem = name.strip_suffix(".jsonl").filter(|_| plain(name));
    let stem = stem.filter(|_| path.is_absolute()).context(MISSING)?;
    let data = read_file(path, budget)?.context(MISSING)?;
    let id = omp_session(&data).context("This OMP chat has no valid session header")?;
    let mut refs = BTreeSet::new();
    blob_refs(&data, &mut refs);
    let mut files = vec![(format!("sessions/{name}"), data)];
    // What the chat spilled, changed and delegated sits beside it in a folder of its name.
    for path in files_under(&dir.join(stem))? {
        if let Some(data) = read_file(&dir.join(stem).join(&path), budget)? {
            if path.ends_with(".jsonl") {
                blob_refs(&data, &mut refs);
            }
            files.push((format!("sessions/{stem}/{path}"), data));
        }
    }
    // A blob that is gone shows as an omitted image; so it does without this.
    for hash in refs {
        if let Some(data) = read_file(&blobs.join(&hash), budget)? {
            files.push((format!("blobs/{hash}"), data));
        }
    }
    Ok(Chat {
        id,
        store: dir.to_str().map(str::to_owned),
        files,
    })
}

/// Adds the blobs that `data` names, each as `blob:sha256:` and its 64 hexadecimal digits.
fn blob_refs(data: &[u8], refs: &mut BTreeSet<String>) {
    const MARK: &[u8] = b"blob:sha256:";
    for at in memchr::memmem::find_iter(data, MARK) {
        let rest = &data[at + MARK.len()..];
        if let Some(hash) = rest
            .get(..64)
            .and_then(|hash| std::str::from_utf8(hash).ok())
            && is_blob(hash)
            && !rest
                .get(64)
                .is_some_and(|next| next.is_ascii_alphanumeric())
        {
            refs.insert(hash.to_owned());
        }
    }
}

fn is_blob(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn unpack_omp(dir: &Path, blobs: &Path, package: &Package<'_>, here: &str) -> Result<String> {
    let mut files = package.files();
    let (session, data) = files.next().context(INVALID)?;
    let name = session.strip_prefix("sessions/").context(INVALID)?;
    let rewriter = package.rewriter(here, dir);
    for (path, data) in files {
        if let Some(path) = path.strip_prefix("sessions/") {
            install(&dir.join(path), &omp_file(&rewriter, path, data))?;
        } else if let Some(hash) = path.strip_prefix("blobs/")
            // A blob is named by the hash of its content: one that is here is the same.
            && !blobs.join(hash).is_file()
        {
            install(&blobs.join(hash), data)?;
        }
    }
    // The session goes in last: only a whole chat can be resumed.
    install(&dir.join(name), &omp_file(&rewriter, name, data))?;
    std::path::absolute(dir.join(name))?
        .into_os_string()
        .into_string()
        .ok()
        .context("OMP's session folder has a path that is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    const ID: &str = "13a4bd52-d747-4e6f-af45-aa09f9201c92";

    /// A device's home with one project folder in it. Both paths are resolved.
    struct Device {
        _dir: tempfile::TempDir,
        home: PathBuf,
        cwd: PathBuf,
    }

    impl Device {
        fn new(project: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().canonicalize().unwrap();
            let cwd = home.join(project);
            fs::create_dir(&cwd).unwrap();
            Self {
                _dir: dir,
                home,
                cwd,
            }
        }

        fn folder(&self) -> &str {
            self.cwd.to_str().unwrap()
        }

        fn claude(&self) -> Store {
            Store::Claude {
                projects: self.home.join(".claude/projects"),
                project: None,
            }
        }

        fn codex(&self) -> Store {
            Store::Codex {
                home: self.home.join(".codex"),
                index: self.home.join(".codex/state_5.sqlite"),
            }
        }

        fn gemini(&self) -> Store {
            Store::Gemini {
                root: self.home.join(".gemini"),
            }
        }

        fn omp(&self) -> Store {
            Store::Omp {
                sessions: self.home.join(".omp/agent/sessions"),
                blobs: self.home.join(".omp/agent/blobs"),
                home: self.home.clone(),
                tmp: self.home.join("tmp"),
            }
        }

        fn unpack(&self, store: &Store, packed: &[(String, Vec<u8>)]) -> Result<String> {
            unpack_in(store, &Package::open(packed)?, &self.cwd)
        }
    }

    fn records(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// `packed` with its metadata changed by `change`.
    fn with_meta(
        packed: &[(String, Vec<u8>)],
        change: impl FnOnce(&mut Value),
    ) -> Vec<(String, Vec<u8>)> {
        let mut packed = packed.to_vec();
        let mut meta = serde_json::from_slice(&packed[0].1).unwrap();
        change(&mut meta);
        packed[0].1 = serde_json::to_vec(&meta).unwrap();
        packed
    }

    fn assert_borrowed(result: Cow<'_, [u8]>, input: &[u8]) {
        assert!(matches!(result, Cow::Borrowed(bytes) if std::ptr::eq(bytes, input)));
    }

    #[test]
    fn unchanged_chat_files_borrow_their_input() {
        let same = Rewriter::new([("/old", "/old")].into_iter());
        let moved = Rewriter::new([("/old", "/new")].into_iter());
        let json = br#"{"cwd":"/old"}"#;
        let rejected = br#"{"text":"/backup/old /old-next /old.txt /elsewhere"}"#;
        let binary = b"\xff/old\0";
        assert_borrowed(same.file("chat.jsonl", json), json);
        assert_borrowed(moved.file("meta.json", rejected), rejected);
        assert_borrowed(moved.file("image.bin", binary), binary);
    }

    #[test]
    fn omp_keeps_the_entire_title_slot_when_rewriting_the_suffix() {
        let moved = Rewriter::new([("/old", "/new/home")].into_iter());
        let title = br#"{"type":"title", "text":"/old", "pad":"  "}"#;
        assert_borrowed(omp_file(&moved, "chat.jsonl", title), title);
        let unchanged = [title.as_slice(), b"\r\n/old-sibling"].concat();
        assert_borrowed(omp_file(&moved, "chat.jsonl", &unchanged), &unchanged);

        let changed = [title.as_slice(), b"\r\n/old/file /old-sibling\n"].concat();
        let expected = [title.as_slice(), b"\r\n/new/home/file /old-sibling\n"].concat();
        assert_eq!(omp_file(&moved, "chat.jsonl", &changed).as_ref(), expected);
    }

    #[test]
    fn gemini_replaces_each_old_project_hash_after_rewriting_paths() {
        let old = "/source";
        let alias = "/private/source";
        let stale = hex(Sha256::digest(old));
        let other = hex(Sha256::digest(alias));
        let here = format!("/destination/{stale}");
        let hash = hex(Sha256::digest(&here));
        let folders = [old.to_owned(), alias.to_owned(), here.clone()];
        let moved = Rewriter::new([(old, here.as_str())].into_iter());

        let same = hash.as_bytes();
        assert_borrowed(gemini_file(&moved, same, &folders, &here), same);
        let hashes = format!("{stale}{stale} {other}");
        assert_eq!(
            gemini_file(&moved, hashes.as_bytes(), &folders, &here).as_ref(),
            format!("{hash}{hash} {hash}").as_bytes()
        );
        assert_eq!(
            gemini_file(&moved, old.as_bytes(), &folders, &here).as_ref(),
            format!("/destination/{hash}").as_bytes()
        );
    }

    #[test]
    fn only_the_folder_and_paths_inside_it_are_rewritten() {
        let rewriter = Rewriter::new([("/", "/z"), ("/a/proj", "/b/new dir")].into_iter());
        let line = json!({
            "cwd": "/a/proj",
            "inside": "/a/proj/src/main.rs:3 (/a/proj) '/a/proj'",
            "siblings": "/a/project2/x /a/proj-old /a/proj.bak /a/proj_v2 /a/proj2",
            "tails": "/backup/a/proj ./a/proj ~/a/proj https://host/a/proj",
            "lines": "/a/proj/x\n/a/proj/y\r\n\t/a/proj",
            "nested": json!({"path": "/a/proj/x", "out": "/a/proj\n/a/proj/y\n"}).to_string(),
            "url": "file:///a/proj/x",
            "sentence": "It is in /a/proj. Next",
        })
        .to_string();
        let moved: Value = serde_json::from_slice(&rewriter.apply(line.as_bytes(), 0)).unwrap();
        assert_eq!(moved["cwd"], "/b/new dir");
        assert_eq!(
            moved["inside"],
            "/b/new dir/src/main.rs:3 (/b/new dir) '/b/new dir'"
        );
        assert_eq!(
            moved["siblings"],
            "/a/project2/x /a/proj-old /a/proj.bak /a/proj_v2 /a/proj2"
        );
        assert_eq!(
            moved["tails"],
            "/backup/a/proj ./a/proj ~/a/proj https://host/a/proj"
        );
        assert_eq!(moved["lines"], "/b/new dir/x\n/b/new dir/y\r\n\t/b/new dir");
        let nested: Value = serde_json::from_str(moved["nested"].as_str().unwrap()).unwrap();
        assert_eq!(nested["path"], "/b/new dir/x");
        assert_eq!(nested["out"], "/b/new dir\n/b/new dir/y\n");
        assert_eq!(moved["url"], "file:///b/new dir/x");
        assert_eq!(moved["sentence"], "It is in /b/new dir. Next");

        // A path is found as JSON spells it, and the longest folder that fits wins.
        let rewriter = Rewriter::new([("/a/q\"x", "/b"), ("/a/q\"x/sub", "/c/é")].into_iter());
        let line = json!({"one": "/a/q\"x/f", "two": "/a/q\"x/sub/f /a/q\"x/sub2"}).to_string();
        let moved: Value = serde_json::from_slice(&rewriter.apply(line.as_bytes(), 0)).unwrap();
        assert_eq!(moved["one"], "/b/f");
        assert_eq!(moved["two"], "/c/é/f /b/sub2");
    }

    #[test]
    fn claude_names_project_folders_as_claude_code_does() {
        assert_eq!(
            claude_project("/private/var/x/caf\u{e9} x"),
            "-private-var-x-caf--x"
        );
        assert_eq!(
            claude_project("/Users/me/my_proj.rs"),
            "-Users-me-my-proj-rs"
        );
        // Claude Code 2.1 named a 273-unit path this way; this one is checked by the same sum.
        let long = format!("/{}/\u{fc}n\u{ef}", "a".repeat(230));
        assert_eq!(
            claude_project(&long),
            format!("-{}-uae3cz", "a".repeat(199))
        );
        assert_eq!(
            claude_project(&format!("/work/{}\u{1f600}", "deep/".repeat(45)))
                .split_at(200)
                .1,
            "-e35lxz"
        );
    }

    #[test]
    fn claude_chat_moves_to_the_folder_claude_resumes_it_from() {
        let (a, b) = (Device::new("proj"), Device::new("other"));
        let (from, to) = (a.folder(), b.folder());
        // Claude Code kept writing where the chat began, not in a folder named for this pane's.
        let began = a.home.join(".claude/projects/-began-elsewhere");
        let beside = began.join(ID);
        fs::create_dir_all(beside.join("subagents")).unwrap();
        let line = |text: &str| {
            let message = json!({"role": "user", "content": text});
            json!({"type": "user", "cwd": from, "sessionId": ID, "message": message}).to_string()
        };
        let said = |folder: &str, store: &Path| {
            format!(
                "read {folder}/src/a.rs, not {from}2/b.rs; notes in {}/memory/x.md",
                store.display()
            )
        };
        let transcript = format!("{ID}.jsonl");
        fs::write(began.join(&transcript), line(&said(from, &began)) + "\n").unwrap();
        fs::write(beside.join("subagents/agent-1.jsonl"), line("sub") + "\n").unwrap();
        fs::write(beside.join("tool.txt"), format!("{from}/raw")).unwrap();
        fs::write(beside.join(".lock"), "").unwrap();
        let packed = pack_in(&a.claude(), ID, &a.cwd).unwrap();
        assert_eq!(packed.len(), 4);
        assert!(
            packed
                .iter()
                .all(|(name, _)| name == META || name.parse::<usize>().is_ok())
        );

        assert_eq!(b.unpack(&b.claude(), &packed).unwrap(), ID);
        let dir = b.home.join(".claude/projects").join(claude_project(to));
        let moved = records(&dir.join(&transcript));
        assert_eq!(moved[0]["cwd"], to);
        assert_eq!(moved[0]["message"]["content"], said(to, &dir));
        let sub = records(&dir.join(ID).join("subagents/agent-1.jsonl"));
        assert_eq!(sub[0]["cwd"], to);
        assert_eq!(
            fs::read_to_string(dir.join(ID).join("tool.txt")).unwrap(),
            format!("{from}/raw")
        );
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(&transcript)), 0o600);

        // The chat comes back longer and takes the place of the copy that stayed here.
        let mut longer = b
            .unpack(&b.claude(), &packed)
            .and_then(|_| pack_in(&b.claude(), ID, &b.cwd))
            .unwrap();
        longer[1]
            .1
            .extend(format!("{}\n", line(&format!("now {to}/c.rs"))).bytes());
        assert_eq!(a.unpack(&a.claude(), &longer).unwrap(), ID);
        let home = a.home.join(".claude/projects").join(claude_project(from));
        let back = records(&home.join(&transcript));
        assert_eq!(back.len(), 2);
        assert_eq!(back[0]["message"]["content"], said(from, &home));
        assert_eq!(back[1]["message"]["content"], format!("now {from}/c.rs"));
        longer[1].1.extend(format!("{}\n", line("third")).bytes());
        a.unpack(&a.claude(), &longer).unwrap();
        assert_eq!(records(&home.join(&transcript)).len(), 3);
        let mut left: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [ID.to_owned(), transcript]);
        assert!(pack_in(&a.claude(), "6e14ccf4-c99e-48d6-b5d0-d3eb34cfb9b8", &a.cwd).is_err());
    }

    #[test]
    fn codex_rollout_moves_and_its_index_follows() {
        let (a, b) = (Device::new("proj"), Device::new("other"));
        let (from, to) = (a.folder(), b.folder());
        let name = format!("rollout-2026-12-01T12-30-00-{ID}.jsonl");
        let day = a.home.join(".codex/sessions/2026/12/01");
        fs::create_dir_all(&day).unwrap();
        let meta = json!({"type": "session_meta", "payload": {"id": ID, "cwd": from}});
        let turn = json!({"type": "turn_context", "payload": {"cwd": from, "roots": [from]}});
        fs::write(day.join(&name), format!("{meta}\n{turn}\n")).unwrap();
        let packed = pack_in(&a.codex(), ID, &a.cwd).unwrap();

        // The chat has been on this device before: its index lists it in another folder.
        let home = b.home.join(".codex");
        fs::create_dir(&home).unwrap();
        let db = Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT, archived INTEGER)")
            .unwrap();
        db.execute("INSERT INTO threads VALUES (?1, '/it/was/here', 1)", [ID])
            .unwrap();
        let refused = b.unpack(&b.codex(), &packed).unwrap_err().to_string();
        assert!(refused.contains("archived"), "{refused}");
        assert!(!home.join("sessions").exists());
        db.execute("UPDATE threads SET archived = 0", []).unwrap();
        assert_eq!(b.unpack(&b.codex(), &packed).unwrap(), ID);
        let moved = records(&home.join("sessions/2026/12/01").join(&name));
        assert_eq!(moved[0]["payload"]["cwd"], to);
        assert_eq!(moved[1]["payload"], json!({"cwd": to, "roots": [to]}));
        let listed: String = db
            .query_row("SELECT cwd FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(listed, to);

        // A rollout that Codex filed elsewhere is replaced where it is.
        let filed = home.join("sessions/2027/01/02");
        fs::create_dir_all(&filed).unwrap();
        fs::rename(
            home.join("sessions/2026/12/01").join(&name),
            filed.join(&name),
        )
        .unwrap();
        fs::write(filed.join(&name), "stale\n").unwrap();
        b.unpack(&b.codex(), &packed).unwrap();
        assert_eq!(records(&filed.join(&name)).len(), 2);
        assert!(!home.join("sessions/2026/12/01").join(&name).exists());

        fs::rename(day.join(&name), day.join(format!("{name}.zst"))).unwrap();
        let refused = pack_in(&a.codex(), ID, &a.cwd).err().unwrap().to_string();
        assert!(refused.contains("compressed"), "{refused}");
        fs::remove_file(day.join(format!("{name}.zst"))).unwrap();
        assert!(pack_in(&a.codex(), ID, &a.cwd).is_err());
    }

    #[test]
    fn gemini_chat_lands_in_the_project_folder_gemini_reads() {
        let (a, b) = (Device::new("proj"), Device::new("other"));
        let (from, to) = (a.folder(), b.folder());
        let root = a.home.join(".gemini");
        let chats = root.join("tmp/proj/chats");
        fs::create_dir_all(&chats).unwrap();
        let registry = json!({"projects": {from: "proj"}}).to_string();
        fs::write(root.join("projects.json"), registry).unwrap();
        // Another chat shares the eight digits that name the file.
        let other = format!("{}-0000-4000-8000-000000000000", &ID[..8]);
        let name = format!("session-2026-12-01T12-30-{}.jsonl", &ID[..8]);
        fs::write(
            chats.join(format!("session-2026-11-30T09-00-{}.jsonl", &ID[..8])),
            format!("{}\n", json!({"sessionId": other})),
        )
        .unwrap();
        let header = json!({"sessionId": ID, "projectHash": hex(Sha256::digest(from))});
        let turn = json!({"id": "1", "type": "user", "content": format!("see {from}/x")});
        fs::write(chats.join(&name), format!("{header}\n{turn}\n")).unwrap();
        let packed = pack_in(&a.gemini(), ID, &a.cwd).unwrap();
        assert_eq!(packed.len(), 2);

        // Gemini has not run in this folder, and another project owns the name it would get.
        let root = b.home.join(".gemini");
        fs::create_dir_all(root.join("history/other")).unwrap();
        fs::write(root.join("history/other/.project_root"), "/some/other").unwrap();
        assert_eq!(b.unpack(&b.gemini(), &packed).unwrap(), ID);
        let project = root.join("tmp/other-1");
        assert_eq!(
            fs::read_to_string(project.join(".project_root")).unwrap(),
            to
        );
        let moved = records(&project.join("chats").join(&name));
        assert_eq!(moved[0]["sessionId"], ID);
        assert_eq!(moved[0]["projectHash"], hex(Sha256::digest(to)));
        assert_eq!(moved[1]["content"], format!("see {to}/x"));
        b.unpack(&b.gemini(), &packed).unwrap();
        assert!(!root.join("tmp/other-2").exists());

        // A registered project keeps its folder, and another chat's file is never replaced.
        let registry = json!({"projects": {to: "named"}}).to_string();
        fs::write(root.join("projects.json"), registry).unwrap();
        b.unpack(&b.gemini(), &packed).unwrap();
        let chat = root.join("tmp/named/chats").join(&name);
        assert_eq!(records(&chat).len(), 2);
        fs::write(&chat, format!("{}\n", json!({"sessionId": other}))).unwrap();
        assert!(b.unpack(&b.gemini(), &packed).is_err());
        assert_eq!(records(&chat).len(), 1);
    }

    #[test]
    fn omp_names_session_folders_as_omp_does() {
        let (home, tmp) = (Path::new("/Users/me"), Path::new("/var/scratch/t"));
        for (cwd, name) in [
            ("/Users/me/code/personal/crit", "-code-personal-crit"),
            ("/Users/me", "-"),
            ("/Users/me/..odd", "--Users-me-..odd--"),
            (
                "/var/scratch/t/ct-research/ompwork/sub",
                "-tmp-ct-research-ompwork-sub",
            ),
            ("/var/scratch/t", "-tmp"),
            ("/opt/homebrew", "--opt-homebrew--"),
            ("/private/tmp", "--private-tmp--"),
        ] {
            assert_eq!(omp_folder(cwd, home, tmp), name);
        }
    }

    #[test]
    fn omp_session_moves_with_what_sits_beside_it() {
        let (a, b) = (Device::new("proj"), Device::new("other"));
        let (from, to) = (a.folder(), b.folder());
        let dir = a.home.join(".omp/agent/sessions/-proj");
        let stem = format!("2026-12-01T12-30-00-000Z_{ID}");
        let beside = dir.join(&stem);
        fs::create_dir_all(beside.join("local")).unwrap();
        let blobs = a.home.join(".omp/agent/blobs");
        fs::create_dir(&blobs).unwrap();
        let image = hex(Sha256::digest(b"image"));
        fs::write(blobs.join(&image), b"image").unwrap();
        // OMP rewrites its title slot in place, so the slot keeps every byte.
        let title = format!(r#"{{"type":"title","v":1,"title":"fix {from}","pad":"   "}}"#);
        let header = json!({"type": "session", "version": 3, "id": ID, "cwd": from});
        let shown = json!({"type": "message", "image": format!("data:image/png;base64,blob:sha256:{image}"),
            "lost": format!("blob:sha256:{}", "f".repeat(64)), "path": format!("{from}/a.rs"),
            "sub": format!("{}/Sub.jsonl", beside.display())});
        let session = dir.join(format!("{stem}.jsonl"));
        fs::write(&session, format!("{title}\n{header}\n{shown}\n")).unwrap();
        fs::write(beside.join("Sub.jsonl"), format!("{title}\n{header}\n")).unwrap();
        fs::write(beside.join("local/0.log"), format!("{from}/raw")).unwrap();
        fs::write(beside.join(".Sub.jsonl.lock.os"), "").unwrap();
        let packed = pack_in(&a.omp(), session.to_str().unwrap(), &a.cwd).unwrap();
        assert_eq!(packed.len(), 5);

        let resume = b.unpack(&b.omp(), &packed).unwrap();
        let dir = b.home.join(".omp/agent/sessions/-other");
        assert_eq!(Path::new(&resume), dir.join(format!("{stem}.jsonl")));
        let text = fs::read_to_string(&resume).unwrap();
        assert_eq!(text.lines().next().unwrap(), title);
        let moved = records(Path::new(&resume));
        assert_eq!(
            moved[1],
            json!({"type": "session", "version": 3, "id": ID, "cwd": to})
        );
        assert_eq!(moved[2]["path"], format!("{to}/a.rs"));
        assert_eq!(
            moved[2]["sub"],
            format!("{}/Sub.jsonl", dir.join(&stem).display())
        );
        let sub = records(&dir.join(&stem).join("Sub.jsonl"));
        assert_eq!(sub[1]["cwd"], to);
        assert_eq!(
            fs::read_to_string(dir.join(&stem).join("local/0.log")).unwrap(),
            format!("{from}/raw")
        );
        assert!(!dir.join(&stem).join(".Sub.jsonl.lock.os").exists());
        let blob = b.home.join(".omp/agent/blobs").join(&image);
        assert_eq!(fs::read(&blob).unwrap(), b"image");

        // A blob must be what its name says, and a session must be the one that was named.
        fs::remove_file(&blob).unwrap();
        let mut forged = packed.clone();
        forged[4].1 = b"other".to_vec();
        assert!(b.unpack(&b.omp(), &forged).is_err());
        assert!(!blob.exists());
        let renamed = with_meta(&packed, |meta| meta["id"] = "another".into());
        assert!(b.unpack(&b.omp(), &renamed).is_err());
        assert!(pack_in(&a.omp(), "relative.jsonl", &a.cwd).is_err());
        assert!(pack_in(&a.omp(), dir.join("none.jsonl").to_str().unwrap(), &a.cwd).is_err());
    }

    #[test]
    fn a_package_from_another_device_cannot_leave_the_store() {
        let (a, b) = (Device::new("proj"), Device::new("other"));
        let began = a
            .home
            .join(".claude/projects")
            .join(claude_project(a.folder()));
        fs::create_dir_all(began.join(ID)).unwrap();
        fs::write(began.join(format!("{ID}.jsonl")), "{}\n").unwrap();
        fs::write(began.join(ID).join("note.txt"), "note").unwrap();
        let packed = pack_in(&a.claude(), ID, &a.cwd).unwrap();
        let named = |name: &str| {
            let mut packed = packed.clone();
            packed[2].0 = name.to_owned();
            packed
        };
        let filed = |path: &str| with_meta(&packed, |meta| meta["files"][1] = path.into());
        let long = "n".repeat(129);
        let other = "6e14ccf4-c99e-48d6-b5d0-d3eb34cfb9b8";
        let mut forged = vec![
            named("../1"),
            named("a/1"),
            named(".1"),
            named(""),
            named(&long),
            named("0"),
            named("2"),
            filed("../../../evil.txt"),
            filed("/tmp/evil.txt"),
            filed(&format!("{ID}/../../evil.txt")),
            filed(&format!("{ID}/.hidden")),
            filed(&format!("{ID}//evil.txt")),
            filed(&format!("{other}/note.txt")),
            filed("note.txt"),
            with_meta(&packed, |meta| {
                meta["files"][0] = format!("{other}.jsonl").into()
            }),
            with_meta(&packed, |meta| meta["id"] = "../../evil".into()),
            with_meta(&packed, |meta| meta["kind"] = "codex".into()),
            with_meta(&packed, |meta| meta["version"] = 2.into()),
            with_meta(&packed, |meta| meta["cwd"] = json!(["relative"])),
            with_meta(&packed, |meta| meta["cwd"] = json!([])),
            with_meta(&packed, |meta| meta["store"] = "relative".into()),
            packed[1..].to_vec(),
            packed[..2].to_vec(),
        ];
        forged.push([&packed[..], &packed[1..2]].concat());
        for (case, forged) in forged.iter().enumerate() {
            assert!(b.unpack(&b.claude(), forged).is_err(), "case {case}");
        }
        assert!(!b.home.join(".claude").exists());
        assert!(!b.home.join("evil.txt").exists());
        assert_eq!(b.unpack(&b.claude(), &packed).unwrap(), ID);

        let refused = pack("opencode", "ses_1", &a.cwd).unwrap_err().to_string();
        assert_eq!(refused, "OpenCode chats cannot be moved yet");
        assert!(pack("bash", ID, &a.cwd).is_err());
        let foreign = with_meta(&packed, |meta| meta["kind"] = "opencode".into());
        let refused = unpack(&foreign, &b.cwd).unwrap_err().to_string();
        assert_eq!(refused, "OpenCode chats cannot be moved yet");
        // A folder JSON cannot spell plainly at every depth takes no chat.
        let quoted = b.home.join("a \"quoted\" folder");
        fs::create_dir(&quoted).unwrap();
        let package = Package::open(&packed).unwrap();
        assert!(unpack_in(&b.claude(), &package, &quoted).is_err());
        assert!(unpack_in(&b.claude(), &package, &b.home.join("missing")).is_err());
    }

    #[test]
    fn a_chat_past_the_size_limit_is_refused() {
        let device = Device::new("proj");
        let file = device.cwd.join("file");
        fs::write(&file, [0; 9]).unwrap();
        let mut budget = 8;
        let refused = read_file(&file, &mut budget).unwrap_err().to_string();
        assert_eq!(refused, TOO_LARGE);
        let mut budget = 12;
        assert_eq!(read_file(&file, &mut budget).unwrap().unwrap().len(), 9);
        assert_eq!(budget, 3);
        std::os::unix::fs::symlink(&file, device.cwd.join("link")).unwrap();
        assert!(
            read_file(&device.cwd.join("link"), &mut budget)
                .unwrap()
                .is_none()
        );
        assert!(
            read_file(&device.cwd.join("none"), &mut budget)
                .unwrap()
                .is_none()
        );
    }
}

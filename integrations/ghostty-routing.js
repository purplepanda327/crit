// macOS osascript -l JavaScript. The pipe stays open while Crit owns the keys.
// EOF releases the table even if Crit is killed before it can run its cleanup.
ObjC.import("Foundation");

function run([tty, surfaceID]) {
    holdShortcuts(Application("com.mitchellh.ghostty"), tty, surfaceID);
}

function holdShortcuts(app, tty, surfaceID) {
    if (!app.running()) throw new Error("Ghostty is no longer running");
    let surface = surfaceID && app.terminals.byId(surfaceID);
    if (!surface || !surface.exists() || surface.tty() !== tty) {
        surface = app.terminals.whose({tty: tty})[0];
    }
    if (!surface || !surface.exists() || surface.tty() !== tty) {
        throw new Error("Cannot find the Ghostty surface for " + tty);
    }

    // A query specifier can change after focus moves or a PTY is reused.
    // Use the stable object ID for both actions.
    const target = app.terminals.byId(surface.id());
    const activate = () => app.performAction("activate_key_table:crit", {on: target});
    let active = false;
    try {
        const input = $.NSFileHandle.fileHandleWithStandardInput;
        while (true) {
            const data = input.readDataOfLength(1);
            const mode = ObjC.unwrap($.NSString.alloc.initWithDataEncoding(data, $.NSUTF8StringEncoding));
            if (mode === "") break;
            if (mode === "+" && !active) {
                if (!activate()) {
                    // An already-open Ghostty may predate installation of the named table.
                    app.performAction("reload_config", {on: target});
                    delay(0.25);
                    if (!activate()) throw new Error("Run crit setup ghostty and reload Ghostty configuration.");
                }
                active = true;
            } else if (mode === "-" && active) {
                if (!app.performAction("deactivate_key_table", {on: target})) {
                    throw new Error("Ghostty could not restore the previous key table.");
                }
                active = false;
            }
        }
    } finally {
        if (active && app.running() && target.exists()) {
            app.performAction("deactivate_key_table", {on: target});
        }
    }
}

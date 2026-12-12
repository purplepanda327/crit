#!/bin/sh
# Route hosted transports to a disposable Git repository. Keep the hosted URL
# in the checkout so discovery, tracking and collision handling are real.
set -eu
export GIT_ALLOW_PROTOCOL=file:fd
case " $* " in
    *" clone "*) if test -f "$HOME/slow-clone"; then /bin/sleep 0.4; fi ;;
    *" fetch "*) if test -f "$HOME/slow-fetch"; then /bin/sleep 2; fi ;;
esac
case " $* " in
    *" --get-url "*|*" fd::"*) ;;
    *" clone "*|*" fetch "*|*" push "*|*" ls-remote "*)
        case "$*" in
            *"https://github.com/alice/app.git"*) url=https://github.com/alice/app.git ;;
            *"https://github.com/org/first.git"*) url=https://github.com/org/first.git ;;
            *"https://company.invalid/company/team/app.git"*) url=https://company.invalid/company/team/app.git ;;
            *) exit 92 ;;
        esac
        case "$url" in
            https://github.com/*) helper=gh; test -n "${GH_CONFIG_DIR:-}" ;;
            https://company.invalid/*) helper=glab; test -n "${GLAB_CONFIG_DIR:-}" ;;
        esac
        case "$*" in *"!$helper auth git-credential"*) ;; *) exit 94 ;; esac
        exec "$TEST_GIT" -c "url.$TEST_UPSTREAM.insteadOf=$url" "$@"
        ;;
esac
exec "$TEST_GIT" "$@"

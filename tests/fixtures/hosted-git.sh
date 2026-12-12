#!/bin/sh
# Network requests target a disposable Git repository. Keep the hosted URL in
# the checkout, so discovery, upstream checks and collision handling are real.
set -eu
export GIT_ALLOW_PROTOCOL=file:fd
case " $* " in
    *" --get-url "*|*" fd::"*) ;;
    *" clone "*|*" fetch "*|*" push "*|*" ls-remote "*)
        case "$*" in
            *"https://github.com/alice/app.git"*) ;;
            *) exit 92 ;;
        esac
        test -n "${GH_CONFIG_DIR:-}" || exit 93
        case "$*" in *'!gh auth git-credential'*) ;; *) exit 94 ;; esac
        exec "$TEST_GIT" -c "url.$TEST_UPSTREAM.insteadOf=https://github.com/alice/app.git" "$@"
        ;;
esac
exec "$TEST_GIT" "$@"

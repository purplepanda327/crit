#!/bin/sh
set -eu
test -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}${GITLAB_TOKEN:-}${CI_JOB_TOKEN:-}" || exit 20
case "$0" in
    */gh)
        test "$GH_CONFIG_DIR" = "$HOME/.config/crit/github" || exit 21
        case "$*" in
            "auth login "*)
                echo 'First copy your one-time code: ABCD-EFGH' >&2
                /bin/sleep 0.3
                ;;
            "api --hostname github.com user") echo '{"login":"alice"}' ;;
            "api --hostname github.com --paginate user/repos?"*)
                echo list >> "$HOME/github-lists"
                if test -f "$HOME/slow-list"; then /bin/sleep 1.5; fi
                echo '[{"full_name":"org/first"}]'
                echo '[{"full_name":"alice/app"},{"full_name":"other/app"}]'
                ;;
            *) exit 22 ;;
        esac
        ;;
    */glab)
        test "$GLAB_CONFIG_DIR" = "$HOME/.config/crit/gitlab" || exit 23
        case "$*" in
            "auth login --hostname company.invalid "*"--device")
                echo 'Use the following code: A123BCDE'
                /bin/sleep 0.3
                ;;
            "api --hostname company.invalid user") echo '{"username":"employee"}' ;;
            "api --hostname company.invalid --paginate projects?membership=true"*)
                echo '[{"path_with_namespace":"company/team/app"}]'
                ;;
            *) exit 24 ;;
        esac
        ;;
esac

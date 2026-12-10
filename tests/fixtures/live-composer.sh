#!/bin/bash
# A cursor-addressed composer, redrawn on every key as in a full-screen chat.
case "$1" in
    --version) echo 2.0.0; exit ;;
    api) echo '{"data":[]}'; exit ;;
esac
/bin/stty raw -echo
read -r rows cols < <(/bin/stty size)
sidebar=32
main=$((cols - sidebar))
room=$((main - 9))
printf '\033[?1049h\033[?25h\033]7501;state=idle\007'
for ((y=1; y<=rows; y++)); do
    printf '\033[%d;%dH\033[48;5;235m\033[K\033[0m' "$y" "$((main + 1))"
done
printf '\033[1;1HConversation\033[1;%dH\033[48;5;235mContext\033[0m\033[%d;1HStatus' "$((main + 2))" "$rows"
label=' Context compacted '
left=$(((main - 4 - ${#label}) / 2))
right=$((main - 4 - ${#label} - left))
printf -v leading '%*s' "$left" ''
printf -v trailing '%*s' "$right" ''
printf '\033[4;3H\033[90m%s\033[1m%s\033[22m%s\033[0m' "${leading// /─}" "$label" "${trailing// /─}"
draft=
while :; do
    lines=()
    rest=$draft
    while (( ${#rest} > room )); do
        line=${rest:0:room}
        if [[ ${rest:room:1} != ' ' && $line == *' '* ]]; then line=${line% *}; fi
        lines+=("$line")
        rest=${rest:${#line}}
        rest=${rest# }
    done
    lines+=("$rest")
    y=$((rows - ${#lines[@]} - 2))
    frame=
    for line in "" "${lines[@]}" ""; do
        printf -v row '\033[%d;3H\033[36m┃\033[0;48;5;238m  %-*s  \033[0m' "$y" "$room" "$line"
        frame+=$row
        ((y++))
    done
    # Clear the previous top rail when backspace reduces the draft's height.
    printf '\033[%d;1H%*s%s\033[%d;%dH' "$((rows - ${#lines[@]} - 3))" "$main" '' "$frame" "$((rows - 2))" "$((6 + ${#rest}))"
    IFS= read -r -n 1 key || exit
    if [[ $key == $'\177' ]]; then draft=${draft%?}; else draft+=$key; fi
done

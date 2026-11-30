IFS= read -r -d '' root || { echo 'okcode: no workspace root on stdin' >&2; exit 3; }
cd -- "$root" 2>/dev/null || { echo "okcode: workspace root not found: $root" >&2; exit 3; }
if find . -maxdepth 0 -printf '' >/dev/null 2>&1; then gnufind=1; else gnufind=; fi
if command -v sha1sum >/dev/null 2>&1; then sha1cmd='sha1sum'; else sha1cmd='shasum -a 1'; fi
hashf() {
    local o
    o=$($sha1cmd < "$1" 2>/dev/null) || return 1
    o=${o%% *}
    [ ${#o} -eq 40 ] || return 1
    printf '%s' "$o"
}
statf() {
    if [ -n "$gnufind" ]; then
        find -L "$1" -maxdepth 0 -type f -printf '%s %T@' 2>/dev/null
    else
        [ -f "$1" ] && stat -L -f '%z %m' "$1" 2>/dev/null
    fi
}
IFS= read -r -d '' want
ps=()
while IFS= read -r -d '' p; do ps+=("./$p"); done
n=${#ps[@]}
[ "$n" -eq 0 ] && exit 0
sha1z=
if [ "$want" = 1 ] && [ "$sha1cmd" = sha1sum ] && sha1sum -z < /dev/null > /dev/null 2>&1; then sha1z=1; fi
{
    if [ -n "$gnufind" ]; then
        for ((o = 0; o < n; o += 500)); do
            find -L "${ps[@]:o:500}" -maxdepth 0 -type f -printf 'S\0%p\0%s %T@\0' 2>/dev/null
        done
        if [ "$want" = 1 ]; then
            if [ -n "$sha1z" ]; then
                for ((o = 0; o < n; o += 500)); do
                    sha1sum -z -- "${ps[@]:o:500}" 2>/dev/null
                done
            else
                for f in "${ps[@]}"; do h=$(hashf "$f") && printf 'H\0%s\0%s\0' "$f" "$h"; done
            fi
        fi
    else
        for f in "${ps[@]}"; do
            s=$(statf "$f")
            [ -n "$s" ] || continue
            printf 'S\0%s\0%s\0' "$f" "$s"
            if [ "$want" = 1 ] && h=$(hashf "$f"); then printf 'H\0%s\0%s\0' "$f" "$h"; fi
        done
    fi
} | base64

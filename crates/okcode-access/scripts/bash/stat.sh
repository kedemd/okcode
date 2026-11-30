# stdin: root, want-hash ("1"/"0"), then one "./<rel>" path per field, then "./.".
# stdout: base64 of NUL-separated records, each keyed by the path exactly as
# the caller named it ("./<rel>"):
#   S <path> "<size> <mtime>"   a regular file (links followed)
#   H <path> <sha1>             its hash (only when asked)
#   "<sha1>  <path>"            the same, straight from `sha1sum -z`
#   D <path> <key>              a directory; only for a path sent as "./<rel>/" (the
#                               root: "./"), which no file can be (statTree)
#   E <n>                       n of the paths were looked at ("*": all of them)
#   T ok                        the last record: nothing died on the way
# A path with no S record is missing / not a regular file; with hash asked and
# no hash record it is unreadable. Both answer "missing" -- and the caller FORGETS a
# missing file, so an incomplete answer must not pass for one: without T, or with
# E short of the paths sent (+ "./."), the caller gets an error. find exits 1
# for a missing path and for a fatal error alike, so its status is not enough: E
# is printed by find itself for a last starting point, which it reaches only after
# all the others. A status above 1 (a signal, a failed exec) drops T.
#
# GNU userland: ONE `find` for every path (and ONE `sha1sum -z`), in slices so
# a huge batch cannot overrun ARG_MAX — a per-path fork costs ~2 ms, and stat is
# the hottest call a caller makes. BSD userland: one stat (+ hash) per path.
# Without hashes the paths never pass through bash (its read loop and array slices
# are most of the time): find reads them itself (-files0-from, findutils 4.9+), else
# xargs -0 hands them to it.
#
# stat BEFORE hashing: a write landing in between pairs a newer hash with an
# older mtime, which the caller's next stat corrects. The reverse order could
# pair an OLD hash with a NEW mtime — a wrong answer that would stick.
IFS= read -r -d '' want || exit 3
done_ok() { printf 'T\0ok\0'; }
# A find with -printf that does not print E (bfs, uutils, …) must cost speed, not every
# answer: each way is tried on nothing but its own last starting point first, and
# the last one is one find (or stat) per path, which needs no E from it.
slices() {
    local e
    [ -n "$gnufind" ] || return 1
    { e=$(find -L .//. -maxdepth 0 \( -type f -printf 'S\0%p\0%s %T@\0' \) -o \( -path .//. -printf 'E\0000\0' \)); } 2>/dev/null
    [ "$e" = E0 ]
}
if [ "$want" != 1 ] && [ -n "$gnufind" ]; then
    { e=$(printf './.\0' | find -L -files0-from - -maxdepth 0 \( -type f -printf 'S\0%p\0%s %T@\0' \) -o \( -path ./. -printf 'E\0*\0' \)); } 2>/dev/null
    if [ "$e" = 'E*' ]; then
        {
            find -L -files0-from - -maxdepth 0 \( -type f -printf 'S\0%p\0%s %T@\0' \) -o \( -path ./. -printf 'E\0*\0' \) -o \( -type d -path '*/' -printf 'D\0%p\0%T@ %C@ %D %i\0' \) 2>/dev/null
            [ $? -le 1 ] && done_ok
        } | base64
        exit
    fi
    if slices && printf 'a\0' | xargs -0 -n 500 true >/dev/null 2>&1; then
        {
            xargs -0 -n 500 sh -c 'find -L "$@" .//. -maxdepth 0 \( -type f -printf "S\0%p\0%s %T@\0" \) -o \( -path .//. -printf "E\000$#\0" \) -o \( -type d -path "*/" -printf "D\0%p\0%T@ %C@ %D %i\0" \) 2>/dev/null; [ $? -le 1 ] || exit 255' sh 2>/dev/null && done_ok
        } | base64
        exit
    fi
fi
ps=()
if ! mapfile -d '' -t ps 2>/dev/null; then
    while IFS= read -r -d '' p; do ps+=("$p"); done
fi
n=${#ps[@]}
sha1z=
if [ "$want" = 1 ] && [ "$sha1cmd" = sha1sum ] && sha1sum -z < /dev/null > /dev/null 2>&1; then sha1z=1; fi
{
    if slices; then
        for ((o = 0; o < n; o += 500)); do
            c=("${ps[@]:o:500}")
            find -L "${c[@]}" .//. -maxdepth 0 \( -type f -printf 'S\0%p\0%s %T@\0' \) -o \( -path .//. -printf "E\000${#c[@]}\0" \) -o \( -type d -path '*/' -printf 'D\0%p\0%T@ %C@ %D %i\0' \) 2>/dev/null
            [ $? -le 1 ] || exit 5
        done
        if [ "$want" = 1 ]; then
            if [ -n "$sha1z" ]; then
                for ((o = 0; o < n; o += 500)); do
                    sha1sum -z -- "${ps[@]:o:500}" 2>/dev/null
                    [ $? -le 1 ] || exit 5
                done
            else
                for f in "${ps[@]}"; do
                    h=$(hashf "$f")
                    r=$?
                    [ $r -le 1 ] || exit 5
                    [ $r -eq 0 ] && printf 'H\0%s\0%s\0' "$f" "$h"
                done
            fi
        fi
    else
        for f in "${ps[@]}"; do
            case $f in
            ./.) continue ;;
            */)
                [ -d "$f" ] || continue
                # the same form tree.sh answers here
                if [ -n "$gnufind" ]; then
                    s=$(find -L "$f" -maxdepth 0 -type d -printf '%T@ %C@ %D %i' 2>/dev/null)
                else
                    s=$(stat -L "${df[@]}" "$f" 2>/dev/null)
                fi
                [ $? -le 1 ] || exit 5
                [ -n "$s" ] && printf 'D\0%s\0%s\0' "$f" "$s"
                continue
                ;;
            esac
            s=$(statf "$f")
            [ $? -le 1 ] || exit 5
            [ -n "$s" ] || continue
            printf 'S\0%s\0%s\0' "$f" "$s"
            if [ "$want" = 1 ]; then
                h=$(hashf "$f")
                r=$?
                [ $r -le 1 ] || exit 5
                [ $r -eq 0 ] && printf 'H\0%s\0%s\0' "$f" "$h"
            fi
        done
        printf 'E\0%s\0' "$n"
    fi
    done_ok
} | base64

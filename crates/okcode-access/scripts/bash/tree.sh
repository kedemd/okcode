# stdin: root, "r" (the whole subtrees) or "1" (just these directories), the count of
# skip names, the names, then one directory per field ("." or "./<rel>"), then "/".
# stdout: base64 of NUL-separated records:
#   N <seconds>                 this host's clock, before anything was listed
#   D <path> <key>              a directory named, or a subdirectory found (see stat.sh)
#   F <path> <size> <mtime>     a regular readable file, not a link
#   E <n>                       n of the directories were looked at
#   T ok                        nothing died on the way
# Skip names and the fixed dot-directory list prune as in list.sh, below the named ones.
# A directory is stat-ed BEFORE it is read: a change in between leaves an older key,
# which the next stat tells from the current one.
dotprune=(.git .hg .svn .okcode .adcode .next .nuxt .svelte-kit .turbo .cache .parcel-cache .venv .tox .mypy_cache .pytest_cache .ruff_cache .gradle .idea .vs .terraform .serverless .yarn .pnpm-store .expo)
IFS= read -r -d '' mode || exit 3
IFS= read -r -d '' k || exit 3
names=("${dotprune[@]}")
for ((i = 0; i < k; i++)); do
    IFS= read -r -d '' s || exit 3
    names+=("$s")
done
args=()
for s in "${names[@]}"; do args+=(-o -name "$s"); done
args=("${args[@]:1}")
depth=()
[ "$mode" = 1 ] && depth=(-maxdepth 1)
ds=()
skipped=0
end=
while IFS= read -r -d '' p; do
    if [ "$p" = / ]; then
        end=1
        break
    fi
    # only real directories (the root may be reached through a link)
    if [ -d "$p" ] && { [ "$p" = . ] || [ ! -L "$p" ]; }; then ds+=("$p"); else skipped=$((skipped + 1)); fi
done
[ -n "$end" ] || exit 3
n=${#ds[@]}
{
    printf 'N\0%s\0E\0%s\0' "$(date +%s)" "$skipped"
    if [ -n "$gnufind" ]; then
        for ((o = 0; o < n; o += 200)); do
            c=("${ds[@]:o:200}")
            find "${c[@]}" /dev/null "${depth[@]}" \( -type d \( "${args[@]}" \) -prune \) -o \( -type d -printf 'D\0%p\0%T@ %C@ %D %i\0' \) -o \( -type f -readable -printf 'F\0%p\0%s\0%T@\0' \) -o \( -path /dev/null -printf "E\000${#c[@]}\0" \) 2>/dev/null
            [ $? -le 1 ] || exit 5
        done
    else
        for d in "${ds[@]}"; do
            # Directories first and by themselves (stat-ed before the files are listed).
            while IFS= read -r -d '' f; do
                if [ "$f" = / ]; then
                    end=2
                    continue
                fi
                if [ -d "$f" ] && [ ! -L "$f" ]; then
                    s=$(stat "${df[@]}" "$f" 2>/dev/null)
                    [ $? -le 1 ] || exit 5
                    [ -n "$s" ] && printf 'D\0%s\0%s\0' "$f" "$s"
                elif [ -f "$f" ] && [ ! -L "$f" ] && [ -r "$f" ]; then
                    s=$(stat "${sf[@]}" "$f" 2>/dev/null)
                    [ $? -le 1 ] || exit 5
                    [ -n "$s" ] && printf 'F\0%s\0%s\0%s\0' "$f" "${s% *}" "${s#* }"
                fi
            done < <(
                for kind in d f; do
                    find "$d" "${depth[@]}" \( -type d \( "${args[@]}" \) -prune \) -o \( -type $kind -print0 \) 2>/dev/null
                    [ $? -le 1 ] || exit
                done
                printf '/\0'
            )
            [ "$end" = 2 ] || exit 5
            end=1
        done
        printf 'E\0%s\0' "$n"
    fi
    printf 'T\0ok\0'
} | base64

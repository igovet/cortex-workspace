# Sourced by repository scripts (POSIX sh and bash). Orchestration and this repository's
# scripts never write to the system /tmp or /var/tmp: temporary files live in the project's
# own `.tmp` directory, which Git ignores locally. This mirrors the runtime's own setup
# (`cortex_core::project_tmp`): a private (0700) `.tmp` below the project folder, ignored
# through the repository's `info/exclude`, never through a tracked file.
#
#   . "$root/scripts/project-tmp.sh"
#   tmp=$(project_tmp "$root")                    # the directory (created when missing)
#   scratch=$(project_scratch "$root" build)      # a fresh private directory in it
#   file=$(project_scratch_file "$root" log)      # a fresh private file in it
#
# Each function prints the path on standard output and returns non-zero (with a message on
# standard error) when it cannot provide it. Nothing here falls back to /tmp.

project_tmp() {
    pt_root=${1:-$PWD}
    case "$pt_root" in /*) ;; *) echo "project-tmp: project folder must be absolute: $pt_root" >&2; return 1 ;; esac
    [ -d "$pt_root" ] || { echo "project-tmp: no such project folder: $pt_root" >&2; return 1; }
    pt_dir="$pt_root/.tmp"
    if [ -L "$pt_dir" ] || { [ -e "$pt_dir" ] && [ ! -d "$pt_dir" ]; }; then
        echo "project-tmp: $pt_dir is not a plain directory" >&2
        return 1
    fi
    [ -d "$pt_dir" ] || (umask 077; mkdir -- "$pt_dir") || return 1
    chmod 700 -- "$pt_dir" || return 1
    # Ignore it locally when the folder is inside a Git repository that does not already.
    if git -C "$pt_root" rev-parse --git-dir >/dev/null 2>&1 &&
       ! git -C "$pt_root" check-ignore -q -- .tmp/probe 2>/dev/null; then
        pt_prefix=$(git -C "$pt_root" rev-parse --show-prefix 2>/dev/null || :)
        pt_exclude=$(git -C "$pt_root" rev-parse --path-format=absolute --git-path info/exclude 2>/dev/null || :)
        if [ -n "$pt_exclude" ]; then
            mkdir -p -- "$(dirname -- "$pt_exclude")" 2>/dev/null || :
            { [ ! -s "$pt_exclude" ] || [ -z "$(tail -c1 "$pt_exclude")" ] || echo; \
              echo '# Cortex: private scratch directory of the orchestration runtime'; \
              echo "/${pt_prefix}.tmp/"; } >>"$pt_exclude" 2>/dev/null || :
        fi
    fi
    printf '%s\n' "$pt_dir"
}

project_scratch() {
    pt_made=$(project_tmp "$1") || return 1
    mktemp -d -- "$pt_made/${2:-scratch}.XXXXXXXX"
}

project_scratch_file() {
    pt_made=$(project_tmp "$1") || return 1
    mktemp -- "$pt_made/${2:-scratch}.XXXXXXXX"
}

# One narrow exception, for this repository's own test suites: their fixtures assert that
# the scratch lies outside every project (the owner-root guards refuse storage below a
# directory holding `.git`, `.cortex` or `.cortex-dev`, and the store refuses tmpfs).
# `project_tmp` is inside the checkout, so such a scratch is made in the first of these that
# is a writable directory with no such marker in any ancestor: the PARENT argument or the
# caller's TMPDIR (a configured build mount's tmp qualifies), `CORTEX_TEST_SCRATCH`, then
# `$XDG_CACHE_HOME/cortex-scratch` and `~/.cache/cortex-scratch`. It is never the system
# /tmp or /var/tmp. A home directory that is itself a Cortex project disqualifies every path
# below it; when nothing qualifies the caller's TMPDIR is kept (the runtime's `.tmp` scratch,
# which the owner-storage guards accept).
#   dir=$(outside_git_scratch cortex-test [PARENT])
# A directory holding `.git` always disqualifies; one holding `.cortex`/`.cortex-dev` does
# unless the path continues through its `.tmp` or `.cache/cortex-scratch` (the same
# exemption as cortex_core::project_tmp::path_in_scratch_of).
has_project_marker() {
    hm_path=$1
    hm_dir=$1
    while [ -n "$hm_dir" ] && [ "$hm_dir" != / ]; do
        [ ! -e "$hm_dir/.git" ] && [ ! -L "$hm_dir/.git" ] || return 0
        if [ -e "$hm_dir/.cortex" ] || [ -L "$hm_dir/.cortex" ] || [ -e "$hm_dir/.cortex-dev" ] || [ -L "$hm_dir/.cortex-dev" ]; then
            hm_rest=${hm_path#"$hm_dir"/}
            case "$hm_rest" in
                .tmp|.tmp/*|.cache/cortex-scratch|.cache/cortex-scratch/*) ;;
                *) return 0 ;;
            esac
        fi
        hm_dir=$(dirname -- "$hm_dir")
    done
    return 1
}
outside_git_scratch() {
    og_prefix=${1:-scratch}
    for og_candidate in "${2:-${TMPDIR:-}}" "${CORTEX_TEST_SCRATCH:-}" \
        "${XDG_CACHE_HOME:+$XDG_CACHE_HOME/cortex-scratch}" "${HOME:+$HOME/.cache/cortex-scratch}"; do
        [ -n "$og_candidate" ] || continue
        case "$og_candidate" in /*) ;; *) continue ;; esac
        [ -d "$og_candidate" ] || (umask 077; mkdir -p -- "$og_candidate") 2>/dev/null || continue
        [ -w "$og_candidate" ] || continue
        og_real=$(cd -- "$og_candidate" && pwd -P) || continue
        has_project_marker "$og_real" && continue
        mktemp -d -- "$og_real/$og_prefix.XXXXXXXX"
        return
    done
    # None qualifies: keep the caller's TMPDIR (the runtime's `.tmp` scratch inside the
    # checkout, which the owner-storage guards accept); without one there is nowhere to go.
    og_candidate=${2:-${TMPDIR:-}}
    if [ -n "$og_candidate" ] && [ -d "$og_candidate" ] && [ -w "$og_candidate" ]; then
        mktemp -d -- "$og_candidate/$og_prefix.XXXXXXXX"
        return
    fi
    echo "project-tmp: no scratch directory; set TMPDIR or CORTEX_TEST_SCRATCH to a writable disk-backed directory" >&2
    return 1
}

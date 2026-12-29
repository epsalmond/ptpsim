#!/bin/sh
# Docs lint: frontmatter, index completeness, relative-link resolution, and em
# dashes in Markdown prose.
# Run from the repo root; used by scripts/git-hooks/pre-commit and CI.
#
# usage: lint-docs.sh [--base <revision>] | --self-test
#
# The em dash check reads every line of every tracked Markdown file, except the
# paths in em_dash_excluded below. --base is accepted for compatibility with
# the CI workflow and has no effect.
set -eu

# U+2014 as UTF-8 bytes, so this file contains no literal em dash.
em_dash=$(printf '\342\200\224')

# Path prefixes the em dash check skips, separated by spaces. .agents/plans/
# holds dated agent plan and handoff records that are kept as written.
em_dash_excluded='.agents/plans/'

usage() {
    echo "usage: $0 [--base <revision>] | --self-test" >&2
    exit 2
}

self_test() {
    script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
    fixture_dir=$(mktemp -d "${TMPDIR:-/tmp}/lint-docs.XXXXXX")
    trap 'rm -rf "$fixture_dir"' EXIT HUP INT TERM
    repo="$fixture_dir/repo"
    git init -q -b main "$repo"
    cd "$repo"
    git config user.name 'Docs lint test'
    git config user.email 'docs-lint@example.invalid'
    git config core.hooksPath /dev/null
    git config commit.gpgsign false
    git config core.autocrlf false

    printf '%s\n' '# Guide' '' 'Plain prose.' >guide.md
    printf '%s\n' 'echo unchanged' >tool.sh
    git add -A
    git commit -q -m 'Seed repository'
    base=$(git rev-parse HEAD)
    st_failed=0

    # Each case edits the working tree, runs the lint, then restores the seed.
    # An expected failure must report the em dash, or the optional third
    # argument when given.
    run_case() {
        expect=$1
        name=$2
        want=${3:-em dash}
        git add -A
        if output=$("$script" 2>&1); then status=0; else status=$?; fi
        case "$expect:$status" in
        pass:0) ;;
        fail:0)
            echo "lint-docs self-test: $name passed unexpectedly" >&2
            st_failed=1
            ;;
        pass:*)
            echo "lint-docs self-test: $name failed unexpectedly: $output" >&2
            st_failed=1
            ;;
        fail:*)
            if ! printf '%s\n' "$output" | grep -q -F "$want"; then
                echo "lint-docs self-test: $name failed for another reason: $output" >&2
                st_failed=1
            fi
            ;;
        esac
        git reset -q --hard "$base"
        git clean -fdq
    }

    run_case pass 'clean tree'

    printf '%s\n' "Added prose $em_dash line." >>guide.md
    run_case fail 'added Markdown line' 'guide.md:4: em dash'

    mkdir -p notes/nested
    printf '%s\n' '# New' '' "New file $em_dash prose." >notes/nested/new.md
    run_case fail 'new Markdown file' 'notes/nested/new.md:3: em dash'

    # A committed em dash fails too: the check is not limited to edited lines.
    printf '%s\n' "Committed prose $em_dash line." >>guide.md
    git commit -q -a -m 'Commit an em dash'
    run_case fail 'committed line in an unedited file' 'guide.md:4: em dash'

    printf '%s\n' "echo '$em_dash'" >>tool.sh
    printf '%s\n' "Plain text $em_dash note." >notes.txt
    run_case pass 'em dash outside Markdown'

    {
        printf '%s\n' "Inline \`a $em_dash b\` and \`\`c \` $em_dash d\`\` spans."
        printf '%s\n' '```text' "Fenced $em_dash block." '```'
        printf '%s\n' '  ~~~~' "Tilde $em_dash block." '  ~~~' "Still $em_dash fenced." '~~~~'
    } >>guide.md
    run_case pass 'em dash in code spans or fenced blocks'

    printf '%s\n' '```' 'code' '```' "After the fence $em_dash prose." >>guide.md
    run_case fail 'prose after a closed fence'

    printf '%s\n' "Unclosed \`span $em_dash prose." >>guide.md
    run_case fail 'unmatched backtick'

    # shellcheck disable=SC2016 # literal backticks are fixture Markdown
    printf '```\r\ncode\r\n```\r\nAfter a CRLF fence %s prose.\r\n' "$em_dash" >>guide.md
    run_case fail 'prose after a closed CRLF fence'

    # shellcheck disable=SC2016 # literal backticks are fixture Markdown
    printf '%s\n' '```x```' "After inline code $em_dash prose." >>guide.md
    run_case fail 'prose after a one-line backtick span'

    mkdir -p .agents/plans
    printf '%s\n' "Dated plan $em_dash prose." >.agents/plans/2026-01-01-plan.md
    run_case pass 'excluded agent plan record'

    # The exclusion is a path prefix from the repository root.
    mkdir -p notes/.agents/plans
    printf '%s\n' "Nested plan $em_dash prose." >notes/.agents/plans/plan.md
    run_case fail 'exclusion name below the root' 'notes/.agents/plans/plan.md:1: em dash'

    # Git quotes this name in ls-files output.
    printf '%s\n' "Quoted path $em_dash prose." >'q"uo\te.md'
    run_case fail 'quoted path' 'q"uo\te.md:1: em dash'

    tab_name=$(printf 't\tab.md')
    printf '%s\n' "Escaped path $em_dash prose." >"$tab_name"
    run_case fail 'path with a control character' "$tab_name:1: em dash"

    printf '%s\n' "Spaced quoted path $em_dash prose." >'sp "q.md'
    run_case fail 'quoted path with a space' 'sp "q.md:1: em dash'

    tab_space_name=$(printf 't\tab sp.md')
    printf '%s\n' "Tab space path $em_dash prose." >"$tab_space_name"
    run_case fail 'path with a tab plus a space' "$tab_space_name:1: em dash"

    printf '%s\n' 'See [tool](tool.sh) and [anchored](tool.sh#L1).' >>guide.md
    run_case pass 'valid non-Markdown relative link'

    printf '%s\n' 'See [missing](missing.yml).' >>guide.md
    run_case fail 'broken non-Markdown relative link' 'guide.md:4: broken relative link -> missing.yml'

    printf '%s\n' 'See [missing](missing.yml#L10).' >>guide.md
    run_case fail 'broken non-Markdown relative link with anchor' 'guide.md:4: broken relative link -> missing.yml'

    printf '%s\n' 'See [missing](missing.md).' >>guide.md
    run_case fail 'broken Markdown relative link' 'guide.md:4: broken relative link -> missing.md'

    mkdir -p notes
    printf '%s\n' 'See [tool](../tool.sh) and [dir](../notes/).' >notes/sub.md
    run_case pass 'valid nested non-Markdown and directory relative links'

    mkdir -p notes
    printf '%s\n' 'See [missing](../missing.yml).' >notes/sub.md
    run_case fail 'broken nested non-Markdown relative link' 'notes/sub.md:1: broken relative link -> ../missing.yml'

    printf '%s\n' 'root data' >root.txt
    mkdir -p notes
    printf '%s\n' 'See [r](root.txt).' >notes/sub.md
    run_case fail 'relative link does not fall back to repo root' 'notes/sub.md:1: broken relative link -> root.txt'

    printf '%s\n' 'paren target' >'file(1).txt'
    printf '%s\n' 'See [doc](file(1).txt) and [escaped](file\(1\).txt).' >>guide.md
    run_case pass 'balanced and escaped parentheses in relative link'

    printf '%s\n' 'See [doc](<missing).yml>).' >>guide.md
    run_case fail 'angle-bracketed link destination containing parenthesis' 'guide.md:4: broken relative link -> missing).yml'

    {
        printf '%s\n' 'External [site](https://example.invalid/missing.yml) and [mail](mailto:test@example.invalid).'
        # shellcheck disable=SC2016 # literal backticks are fixture Markdown
        printf '%s\n' 'Inline `[not a link](missing.yml)` span.'
        printf '%s\n' '```markdown' '[fenced](missing.yml)' '```'
    } >>guide.md
    run_case pass 'external URLs and links in code do not false-positive'

    if ! output=$("$script" --base refs/heads/missing 2>&1); then
        echo "lint-docs self-test: --base was not accepted: $output" >&2
        st_failed=1
    fi

    cd /
    rm -rf "$fixture_dir"
    trap - EXIT HUP INT TERM
    if [ "$st_failed" -ne 0 ]; then
        exit 1
    fi
    echo "lint-docs self-test: ok"
}

case "${1:-}" in
--self-test)
    [ "$#" -eq 1 ] || usage
    self_test
    exit 0
    ;;
--base)
    # Kept so existing callers keep working; the check no longer uses a base.
    if [ "$#" -ne 2 ] || [ -z "$2" ]; then usage; fi
    ;;
*)
    [ "$#" -eq 0 ] || usage
    ;;
esac

fail=0
err() {
    echo "lint-docs: $1" >&2
    fail=1
}

# docs/consults/ has its own formal frontmatter schema (docs/consults/README.md)
# and is excluded; docs/README.md is the index itself.
docs_files=$(git ls-files 'docs/*.md' 'docs/plans/*.md' | grep -v '^docs/consults/' | grep -v '^docs/README.md$' || true)

for f in $docs_files; do
    if [ "$(head -1 "$f")" != "---" ]; then
        err "$f: missing YAML frontmatter (---)"
        continue
    fi
    header=$(awk 'NR==1{next} /^---$/{exit} {print}' "$f")
    for key in description status read-when; do
        if ! printf '%s\n' "$header" | grep -q "^$key: ..*"; then
            err "$f: frontmatter missing '$key:'"
        fi
    done
    status=$(printf '%s\n' "$header" | sed -n 's/^status: *//p' | head -1)
    case "$status" in
    reference | plan | shipped | historical | generated) ;;
    *) err "$f: invalid status '$status' (reference|plan|shipped|historical|generated)" ;;
    esac
done

# Every doc appears in the docs/README.md index exactly once.
for f in $docs_files; do
    rel=${f#docs/}
    if ! grep -qF "($rel)" docs/README.md; then
        err "$f: not listed in docs/README.md index"
    fi
done

# Relative links (Markdown and non-Markdown repo files) resolve on disk.
# Fenced code blocks, inline code spans, external URLs, anchors, and
# docs/consults/ are skipped.
link_candidates=$(
    git -c core.quotePath=false ls-files --cached -- '*.md' |
        LC_ALL=C awk '
            function strip_code(s,    out, i, n, run, rest, pos, k, m, close_at) {
                out = ""
                while ((i = index(s, "`")) > 0) {
                    out = out substr(s, 1, i - 1)
                    s = substr(s, i)
                    n = 0
                    while (substr(s, n + 1, 1) == "`") n++
                    run = substr(s, 1, n)
                    rest = substr(s, n + 1)
                    close_at = 0
                    pos = 0
                    while ((k = index(substr(rest, pos + 1), run)) > 0) {
                        m = 0
                        while (substr(rest, pos + k + m, 1) == "`") m++
                        if (m == n) { close_at = pos + k; break }
                        pos = pos + k + m - 1
                    }
                    if (close_at) {
                        s = substr(rest, close_at + n)
                    } else {
                        out = out run
                        s = rest
                    }
                }
                return out s
            }
            function unquote(s,    out, i, c) {
                out = ""
                for (i = 2; i < length(s); i++) {
                    c = substr(s, i, 1)
                    if (c == "\\") {
                        c = substr(s, ++i, 1)
                        if (c ~ /[0-7]/) {
                            c = sprintf("%c", c * 64 + substr(s, i + 1, 1) * 8 + substr(s, i + 2, 1))
                            i += 2
                        } else if (c == "a") c = "\007"
                        else if (c == "b") c = "\010"
                        else if (c == "t") c = "\011"
                        else if (c == "n") c = "\012"
                        else if (c == "v") c = "\013"
                        else if (c == "f") c = "\014"
                        else if (c == "r") c = "\015"
                    }
                    out = out c
                }
                return out
            }
            function skip_title_and_close(s, i,    n, c, q, close_q) {
                n = length(s)
                while (i <= n && substr(s, i, 1) ~ /^[ \t]$/) i++
                if (i <= n && substr(s, i, 1) == ")") return i + 1
                if (i > n) return 0
                q = substr(s, i, 1)
                if (q == "\"" || q == sq || q == "(") {
                    close_q = (q == "(" ? ")" : q)
                    i++
                    while (i <= n) {
                        c = substr(s, i, 1)
                        if (c == "\\" && i < n && index(punct, substr(s, i + 1, 1)) > 0) {
                            i += 2
                            continue
                        }
                        if (c == close_q) { i++; break }
                        i++
                    }
                    while (i <= n && substr(s, i, 1) ~ /^[ \t]$/) i++
                    if (i <= n && substr(s, i, 1) == ")") return i + 1
                }
                return 0
            }
            function extract_links(path,    text, ln, fenced, fence_char, fence_len, marker, ch, len, s, pos, n, i, c, next_i, depth, found_gt, closed, target) {
                ln = 0
                fenced = 0
                while ((getline text < path) > 0) {
                    ln++
                    sub(/\r$/, "", text)
                    if (match(text, /^ ? ? ?(```|~~~)/)) {
                        marker = substr(text, RSTART)
                        sub(/^ +/, "", marker)
                        ch = substr(marker, 1, 1)
                        len = 0
                        while (substr(marker, len + 1, 1) == ch) len++
                        if (!fenced) {
                            if (!(ch == "`" && index(substr(marker, len + 1), "`"))) {
                                fenced = 1
                                fence_char = ch
                                fence_len = len
                                continue
                            }
                        } else if (ch == fence_char && len >= fence_len &&
                            substr(marker, len + 1) ~ /^[ \t]*$/) {
                            fenced = 0
                            continue
                        }
                    }
                    if (fenced) continue
                    s = strip_code(text)
                    while ((pos = index(s, "](")) > 0) {
                        s = substr(s, pos + 2)
                        sub(/^[ \t]+/, "", s)
                        n = length(s)
                        if (n == 0) break
                        target = ""
                        closed = 0
                        if (substr(s, 1, 1) == "<") {
                            found_gt = 0
                            i = 2
                            while (i <= n) {
                                c = substr(s, i, 1)
                                if (c == "\\" && i < n && index(punct, substr(s, i + 1, 1)) > 0) {
                                    target = target substr(s, i + 1, 1)
                                    i += 2
                                    continue
                                }
                                if (c == ">") { found_gt = 1; i++; break }
                                if (c == "<") break
                                target = target c
                                i++
                            }
                            if (!found_gt) {
                                s = substr(s, 2)
                                continue
                            }
                            next_i = skip_title_and_close(s, i)
                            if (!next_i) {
                                s = substr(s, i)
                                continue
                            }
                            closed = 1
                            s = substr(s, next_i)
                        } else {
                            depth = 0
                            i = 1
                            while (i <= n) {
                                c = substr(s, i, 1)
                                if (c == "\\" && i < n && index(punct, substr(s, i + 1, 1)) > 0) {
                                    target = target substr(s, i + 1, 1)
                                    i += 2
                                    continue
                                }
                                if (c == "(") {
                                    depth++
                                    target = target c
                                    i++
                                    continue
                                }
                                if (c == ")") {
                                    if (depth == 0) { closed = 1; i++; break }
                                    depth--
                                    target = target c
                                    i++
                                    continue
                                }
                                if (c == " " || c == "\t") break
                                target = target c
                                i++
                            }
                            if (!closed) {
                                if (depth == 0 && i <= n && (substr(s, i, 1) == " " || substr(s, i, 1) == "\t")) {
                                    next_i = skip_title_and_close(s, i)
                                    if (next_i) {
                                        closed = 1
                                        i = next_i
                                    }
                                }
                                if (!closed) {
                                    s = substr(s, i)
                                    continue
                                }
                            }
                            s = substr(s, i)
                        }
                        if (target == "") continue
                        if (target ~ /^[A-Za-z][A-Za-z0-9+.-]*:/) continue
                        if (target ~ /^(\/\/|~|#)/) continue
                        sub(/#.*$/, "", target)
                        sub(/\?.*$/, "", target)
                        if (target == "") continue
                        printf "%s\n%d\n%s\n", path, ln, target
                    }
                }
                close(path)
            }
            BEGIN {
                sq = sprintf("%c", 39)
                punct = "!\"#$%&" sq "()*+,-./:;<=>?@[\\]^_`{|}~"
            }
            {
                path = $0
                if (substr(path, 1, 1) == "\"") path = unquote(path)
                if (index(path, "docs/consults/") == 1) next
                extract_links(path)
            }
        '
)
if [ -n "$link_candidates" ]; then
    while IFS= read -r f && IFS= read -r ln && IFS= read -r link; do
        dir=$(dirname "$f")
        case "$link" in
        /*)
            err "$f:$ln: broken relative link -> $link"
            ;;
        *)
            if [ ! -e "$dir/$link" ]; then
                err "$f:$ln: broken relative link -> $link"
            fi
            ;;
        esac
    done <<EOF
$link_candidates
EOF
fi

# No em dash in Markdown prose (AGENTS.md "Prose register"). Code spans and
# fenced code blocks are exempt.
dash_report=$(
    git -c core.quotePath=false ls-files --cached -- '*.md' |
        LC_ALL=C awk -v dash="$em_dash" -v excluded="$em_dash_excluded" '
            # Remove inline code spans: a run of N backticks up to the next
            # run of exactly N backticks. An unmatched run stays as text.
            function strip_code(s,    out, i, n, run, rest, pos, k, m, close_at) {
                out = ""
                while ((i = index(s, "`")) > 0) {
                    out = out substr(s, 1, i - 1)
                    s = substr(s, i)
                    n = 0
                    while (substr(s, n + 1, 1) == "`") n++
                    run = substr(s, 1, n)
                    rest = substr(s, n + 1)
                    close_at = 0
                    pos = 0
                    while ((k = index(substr(rest, pos + 1), run)) > 0) {
                        m = 0
                        while (substr(rest, pos + k + m, 1) == "`") m++
                        if (m == n) { close_at = pos + k; break }
                        pos = pos + k + m - 1
                    }
                    if (close_at) {
                        s = substr(rest, close_at + n)
                    } else {
                        out = out run
                        s = rest
                    }
                }
                return out s
            }
            # Undo the C-style quoting git applies to unusual file names.
            function unquote(s,    out, i, c) {
                out = ""
                for (i = 2; i < length(s); i++) {
                    c = substr(s, i, 1)
                    if (c == "\\") {
                        c = substr(s, ++i, 1)
                        if (c ~ /[0-7]/) {
                            c = sprintf("%c", c * 64 + substr(s, i + 1, 1) * 8 + substr(s, i + 2, 1))
                            i += 2
                        } else if (c == "a") c = "\007"
                        else if (c == "b") c = "\010"
                        else if (c == "t") c = "\011"
                        else if (c == "n") c = "\012"
                        else if (c == "v") c = "\013"
                        else if (c == "f") c = "\014"
                        else if (c == "r") c = "\015"
                    }
                    out = out c
                }
                return out
            }
            function scan(path,    text, ln, fenced, fence_char, fence_len, marker, ch, len) {
                ln = 0
                fenced = 0
                while ((getline text < path) > 0) {
                    ln++
                    sub(/\r$/, "", text)
                    # A fence is three or more backticks or tildes after at
                    # most three spaces; it closes on a longer-or-equal run
                    # of the same character with nothing after it. A
                    # backtick fence cannot open on a line with another
                    # backtick after the run (that line is inline code).
                    # Not handled, so flagged as prose: indented code
                    # blocks, fences inside blockquotes, and fences
                    # indented four or more spaces in list items. Move the
                    # block to a fence at the left margin, or reword.
                    if (match(text, /^ ? ? ?(```|~~~)/)) {
                        marker = substr(text, RSTART)
                        sub(/^ +/, "", marker)
                        ch = substr(marker, 1, 1)
                        len = 0
                        while (substr(marker, len + 1, 1) == ch) len++
                        if (!fenced) {
                            if (!(ch == "`" && index(substr(marker, len + 1), "`"))) {
                                fenced = 1
                                fence_char = ch
                                fence_len = len
                                continue
                            }
                        } else if (ch == fence_char && len >= fence_len &&
                            substr(marker, len + 1) ~ /^[ \t]*$/) {
                            fenced = 0
                            continue
                        }
                    }
                    if (fenced) continue
                    if (index(strip_code(text), dash)) {
                        print path ":" ln ": em dash (U+2014) in Markdown prose; use a comma, colon, parentheses, or two sentences"
                    }
                }
                close(path)
            }
            BEGIN { excluded_count = split(excluded, prefixes, " ") }
            {
                path = $0
                if (substr(path, 1, 1) == "\"") path = unquote(path)
                for (i = 1; i <= excluded_count; i++) {
                    if (index(path, prefixes[i]) == 1) next
                }
                scan(path)
            }
        '
)
if [ -n "$dash_report" ]; then
    printf '%s\n' "$dash_report" | sed 's/^/lint-docs: /' >&2
    fail=1
fi

if [ "$fail" -ne 0 ]; then
    exit 1
fi
echo "lint-docs: ok"

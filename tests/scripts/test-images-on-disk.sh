#!/usr/bin/env bash
# Disk images in the tests stay on disk.
#
# A test that needs an image keeps it in a file and holds only what it is
# working on: a structure, a grain, a mebibyte of a comparison. Holding a
# whole image, or a copy of it, wastes memory for as long as the test runs,
# and libtest multiplies it by every test running at once. The suite used to
# do it three ways, and this refuses each of them in every tracked Rust file
# under tests/:
#
#   1. A whole-file read: `fs::read(` or `.read_to_end(`. Read a region
#      (tests/common: `read_region`, `u32_at`, `u64_at`) or compare a chunk
#      at a time (`first_difference`, `first_read_difference`).
#   2. An in-memory device: a type the file implements `BlockRead` or
#      `BlockDevice` for whose definition holds the bytes (`Vec<u8>`, a
#      byte array, a map). A wrapper that forwards to a device over a file
#      holds none and is fine.
#   3. A mebibyte-scale buffer spelled out: `vec![x; N * 1024 * 1024]` or
#      `<< 20`. Write it to a file a chunk at a time instead
#      (`write_generated`).
#
# A line that genuinely needs one of these says why, with
# `// image-guard: allow <reason>` on the same line. The fuzz gate's seeds
# are the case today: a mutated seed is the decoder's input itself.
#
#   bash tests/scripts/test-images-on-disk.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

fail() { echo "FAIL  $*" >&2; exit 1; }

# Every offending line in the tracked tests/**/*.rs of <root> (a git work
# tree), as path:line: text.
scan() {
    local root="$1"
    git -C "$root" ls-files -z -- 'tests/*.rs' 'tests/**/*.rs' |
        (cd "$root" && xargs -0 perl -e '
            my $allow = qr{//\s*image-guard:\s*allow\b};
            for my $file (@ARGV) {
                open(my $fh, "<", $file) or die "read $file: $!";
                my @lines = <$fh>;
                close $fh;
                my $text = join("", @lines);
                my %flag;
                for my $i (0 .. $#lines) {
                    my $l = $lines[$i];
                    next if $l =~ $allow;
                    next if $l =~ m{^\s*//};
                    $flag{$i} = 1 if $l =~ /\bfs::read\s*\(/ || $l =~ /\.read_to_end\s*\(/;
                    $flag{$i} = 1
                        if $l =~ /vec!\[[^\];]*;[^\]]*(?:1024\s*\*\s*1024|<<\s*20)/;
                }
                # Types the file implements a block-device trait for.
                while ($text =~ /impl(?:<[^>]*>)?\s+(?:[\w:]+::)?Block(?:Read|Device)\s+for\s+(\w+)/g) {
                    my $name = $1;
                    # The type definition: a tuple struct up to `;`, or a
                    # braced body up to its closing brace.
                    next unless $text =~ /struct\s+\Q$name\E\b(?:<[^>]*>)?\s*(\(.*?\)\s*;|\{[^}]*\})/s;
                    my ($body, $at) = ($1, $-[0]);
                    next unless $body =~ /Vec<u8>|\[u8\s*;|Map</;
                    my $line = (substr($text, 0, $at) =~ tr/\n//);
                    $flag{$line} = 1 unless $lines[$line] =~ $allow;
                }
                for my $i (sort { $a <=> $b } keys %flag) {
                    my $l = $lines[$i];
                    chomp $l;
                    printf "%s:%d: %s\n", $file, $i + 1, $l;
                }
            }
        ')
}

mkdir -p "$REPO/tmp"
SANDBOX="$(mktemp -d "$REPO/tmp/images-on-disk.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM

# --- 1. The scan recognises every shape it refuses. ----------------------
#
# Without this a pattern that matched nothing -- a typo, a perl that reads
# the expression differently -- would pass the real tree having checked
# nothing.
git -C "$SANDBOX" init -q
mkdir -p "$SANDBOX/tests/common" "$SANDBOX/src"
cat > "$SANDBOX/tests/bad.rs" <<'EOF'
struct Image {
    bytes: Vec<u8>,
}
impl BlockRead for Image {}
struct Pages(std::collections::BTreeMap<u64, [u8; 512]>);
impl fs_core::BlockDevice for Pages {}
fn whole(p: &Path) -> Vec<u8> { std::fs::read(p).unwrap() }
fn drain(f: &mut File, v: &mut Vec<u8>) { f.read_to_end(v).unwrap(); }
fn big() -> Vec<u8> { vec![0u8; 8 * 1024 * 1024] }
fn bigger() -> Vec<u8> { vec![0xAA; 64 << 20] }
EOF
cat > "$SANDBOX/tests/common/fine.rs" <<'EOF'
// std::fs::read(p) in a comment is not a read.
struct Forwarding {
    inner: Arc<dyn BlockDevice>,
}
impl BlockRead for Forwarding {}
struct Failing(u64);
impl BlockRead for Failing {}
fn text(p: &Path) -> String { std::fs::read_to_string(p).unwrap() }
fn chunk() -> Vec<u8> { vec![0u8; CHUNK] }
fn seed(f: &mut File, v: &mut Vec<u8>) { f.read_to_end(v).unwrap(); } // image-guard: allow fuzz input
EOF
# Outside tests/ is not this guard's business, and an untracked file is not
# the repository's.
printf 'fn f() { std::fs::read("x"); }\n' > "$SANDBOX/src/lib.rs"
printf 'fn f() { std::fs::read("x"); }\n' > "$SANDBOX/tests/untracked.rs"
git -C "$SANDBOX" add tests/bad.rs tests/common/fine.rs src/lib.rs

found="$(scan "$SANDBOX")"
expect=(
    "tests/bad.rs:1:"
    "tests/bad.rs:5:"
    "tests/bad.rs:7:"
    "tests/bad.rs:8:"
    "tests/bad.rs:9:"
    "tests/bad.rs:10:"
)
for e in "${expect[@]}"; do
    grep -qF "$e" <<<"$found" || fail "the scan missed $e"$'\n'"$found"
done
count="$(grep -c . <<<"$found")"
[[ "$count" -eq ${#expect[@]} ]] ||
    fail "the scan found $count lines, expected ${#expect[@]}:"$'\n'"$found"

# --- 2. The repository holds none of them. --------------------------------
found="$(scan "$REPO")"
if [[ -n "$found" ]]; then
    echo "FAIL  these hold a disk image in memory; keep it on disk (see this script's header):" >&2
    printf '%s\n' "$found" >&2
    exit 1
fi

echo "PASS  every test keeps its disk images on disk"

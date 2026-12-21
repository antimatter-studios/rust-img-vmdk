# `resize` grows and shrinks a monolithicSparse image the oracle accepts: the
# header and descriptor record the rounded size, existing data stays where it
# was, new grain directories and grain tables are allocated past the old
# coverage, and a shrink over allocated grains is refused untouched.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1
MiB=1048576

# fill FILE: patterns in the first four grains, the second grain table and the
# last sector of an 8 MiB image.
fill8() {
    head -c 8192 /dev/urandom >a.bin
    img.vmdk "$1" write --offset 4096 <a.bin >/dev/null
    check "$1: writing the first grains exits 0" test $? -eq 0
    head -c 4096 /dev/urandom >b.bin
    img.vmdk "$1" write --offset $((3 * MiB + 64 * 1024 + 17)) <b.bin >/dev/null
    check "$1: writing across a grain boundary exits 0" test $? -eq 0
    head -c 512 /dev/urandom >c.bin
    img.vmdk "$1" write --offset $((8 * MiB - 512)) <c.bin >/dev/null
    check "$1: writing the last sector exits 0" test $? -eq 0
}

# GROW: 8 MiB has one grain table and one directory sector; 200 MiB has
# seven grain tables and a larger directory, past the old coverage.
qemu-img create -q -f vmdk grow.vmdk 8M
fill8 grow.vmdk
qemu-img convert -f vmdk -O raw grow.vmdk grow.before.raw
img.vmdk grow.vmdk resize 200M >grow.json
check "grow to 200M exits 0" test $? -eq 0
jq_check "grow reports the info envelope" \
    '[keys_unsorted[]] == ["format","virtual_size","block_size","backing","dirty","vmdk"]' grow.json
jq_check "grow reports the new virtual_size" \
    '.virtual_size == 209715200 and .dirty == false' grow.json
img.vmdk grow.vmdk info >grow.info.json
same "grow reports what info then reads" grow.json grow.info.json
qemu-img info -f vmdk --output=json grow.vmdk >grow.qemu.json
jq_check "qemu-img reports the new virtual size" \
    '."virtual-size" == 209715200' grow.qemu.json
check "qemu-img check accepts the grown image" qemu-img check -q -f vmdk grow.vmdk

cp grow.before.raw grow.want.raw
truncate -s 200M grow.want.raw
qemu-img convert -f vmdk -O raw grow.vmdk grow.qemu.raw
same "qemu-img reads old bytes unchanged and the tail zero" grow.qemu.raw grow.want.raw
img.vmdk grow.vmdk read >grow.ours.raw
same "our whole-disk read agrees with qemu-img after growing" grow.ours.raw grow.want.raw

# A write into the new tail uses the new grain directory and grain table, and
# the oracle sees it as well.
head -c 65536 /dev/urandom >tail.bin
img.vmdk grow.vmdk write --offset $((100 * MiB)) <tail.bin >/dev/null
check "a write into the grown tail exits 0" test $? -eq 0
check "qemu-img check accepts the write into the grown tail" qemu-img check -q -f vmdk grow.vmdk
dd if=tail.bin of=grow.want.raw bs=1 seek=$((100 * MiB)) conv=notrunc 2>/dev/null
qemu-img convert -f vmdk -O raw grow.vmdk grow.after.raw
same "qemu-img reads the write into the new grain table" grow.after.raw grow.want.raw

# Shrinking over an allocated grain in the removed tail is refused, and the
# image is left exactly as it was.
cp grow.vmdk refuse.vmdk
cp refuse.vmdk refuse.before
expect_error "a shrink over allocated grains" 1 img.vmdk refuse.vmdk resize 16M
jq_check "the refusal says allocated grains are in the removed tail" \
    '.error | test("allocated")' error.json
same "the refused shrink left the image as it was" refuse.vmdk refuse.before

# A shrink whose removed tail has no allocated grains gives an image the
# oracle accepts, with the retained bytes identical to before.
qemu-img create -q -f vmdk shrink.vmdk 8M
head -c 8192 /dev/urandom >s.bin
img.vmdk shrink.vmdk write --offset 4096 <s.bin >/dev/null
check "shrink: writing the first grains exits 0" test $? -eq 0
head -c 4096 /dev/urandom >s2.bin
img.vmdk shrink.vmdk write --offset $((3 * MiB + 64 * 1024 + 17)) <s2.bin >/dev/null
check "shrink: writing across a grain boundary exits 0" test $? -eq 0
qemu-img convert -f vmdk -O raw shrink.vmdk shrink.before.raw
img.vmdk shrink.vmdk resize 8M >/dev/null
check "grow to the same sector count exits 0" test $? -eq 0
img.vmdk shrink.vmdk resize 4M >shrink.json
check "shrink to 4M exits 0" test $? -eq 0
jq_check "shrink reports the new virtual_size and a clean close" \
    '.virtual_size == 4194304 and .dirty == false' shrink.json
qemu-img info -f vmdk --output=json shrink.vmdk >shrink.qemu.json
jq_check "qemu-img reports the shrunk size" '."virtual-size" == 4194304' shrink.qemu.json
check "qemu-img check accepts the shrunk image" qemu-img check -q -f vmdk shrink.vmdk
qemu-img convert -f vmdk -O raw shrink.vmdk shrink.qemu.raw
head -c 4194304 shrink.before.raw >shrink.want.raw
same "the first 4M bytes of the shrunk image are unchanged" shrink.qemu.raw shrink.want.raw
img.vmdk shrink.vmdk read >shrink.ours.raw
same "our whole-disk read agrees with qemu-img after shrinking" shrink.ours.raw shrink.want.raw

# A size that is not a whole sector is rounded up, as create and qemu-img
# round it.
qemu-img create -q -f vmdk round.vmdk 8M
img.vmdk round.vmdk resize 4194305 >round.json
check "a sub-sector shrink target exits 0" test $? -eq 0
jq_check "a sub-sector size rounds up to a whole sector" \
    '.virtual_size == 4194816' round.json
check "qemu-img check accepts the rounded shrink" qemu-img check -q -f vmdk round.vmdk

# Bad sizes are refused without changing the image.
cp shrink.vmdk bad.vmdk
cp bad.vmdk bad.before
expect_error "a zero size" 2 img.vmdk bad.vmdk resize 0
expect_error "an unparseable size" 2 img.vmdk bad.vmdk resize plenty
expect_error "a size too large to parse" 2 img.vmdk bad.vmdk resize 99999999999T
expect_error "a size that does not fit after rounding" 2 img.vmdk bad.vmdk resize 18446744073709551615
same "the refused sizes left the image as it was" bad.vmdk bad.before

# A streamOptimized image and a read-only file are refused untouched.
qemu-img convert -f raw -O vmdk -o subformat=streamOptimized shrink.before.raw stream.vmdk
cp stream.vmdk stream.before
expect_error "a streamOptimized image" 3 img.vmdk stream.vmdk resize 8M
jq_check "the streamOptimized refusal names the read-only compression" \
    '.error | test("stream-optimized")' error.json
same "the refused streamOptimized image is as it was" stream.vmdk stream.before

cp shrink.vmdk locked.vmdk
chmod 0444 locked.vmdk
cp locked.vmdk locked.before
expect_error "a read-only file" 1 img.vmdk locked.vmdk resize 8M
same "the read-only file is as it was" locked.vmdk locked.before
chmod 0644 locked.vmdk

finish

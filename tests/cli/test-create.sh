# `create` makes a monolithicSparse image the oracle reads: the size the
# header and descriptor record (rounded up to whole sectors, as qemu-img
# rounds it), the layout qemu-img reports, every byte zero and writable.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1

# zeros FILE N: N zero bytes in FILE.
zeros() {
    dd if=/dev/zero of="$1" bs=512 count=$(($2 / 512)) 2>/dev/null
}

for size in 8M 72M; do
    img="created-$size.vmdk"
    img.vmdk "$img" create "$size" >"$img.json"
    check "create $size exits 0" test $? -eq 0
    check "create $size made a file" test -s "$img"
    jq_check "$img: the report is the info envelope" \
        '[keys_unsorted[]] == ["format","virtual_size","block_size","backing","dirty","vmdk"]' "$img.json"
    img.vmdk "$img" info >"$img.info.json"
    same "$img: create reports what info then reads" "$img.json" "$img.info.json"

    qemu-img info -f vmdk --output=json "$img" >"$img.qemu.json"
    ours="$(jq '.virtual_size' "$img.json")"
    theirs="$(jq '."virtual-size"' "$img.qemu.json")"
    check "$img: virtual_size $ours is qemu-img's $theirs" test "$ours" = "$theirs"
    asked="$(case "$size" in 8M) echo 8388608 ;; 72M) echo 75497472 ;; esac)"
    check "$img: virtual_size is the $asked asked for" test "$ours" -eq "$asked"
    jq_check "$img: qemu-img reads monolithicSparse" \
        '."format-specific".data."create-type" == "monolithicSparse"' "$img.qemu.json"
    jq_check "$img: qemu-img reads the 64 KiB grain size" \
        '."cluster-size" == 65536' "$img.qemu.json"
    jq_check "$img: qemu-img reads one extent in this file" \
        '."format-specific".data.extents | length == 1' "$img.qemu.json"
    jq_check "$img: qemu-img reads no backing file" \
        '."backing-filename" == null' "$img.qemu.json"
    jq_check "$img: block_size is qemu-img's cluster size" \
        --slurpfile q "$img.qemu.json" '.block_size == $q[0]."cluster-size"' "$img.json"
    jq_check "$img: create_type is monolithicSparse" \
        '.vmdk.create_type == "monolithicSparse"' "$img.json"
    jq_check "$img: a redundant grain directory is declared" \
        '.vmdk.redundant_grain_directory == true' "$img.json"
    jq_check "$img: dirty is false" '.dirty == false' "$img.json"

    check "$img: qemu-img check accepts it" qemu-img check -q -f vmdk "$img"

    qemu-img convert -f vmdk -O raw "$img" "$img.qemu.raw"
    zeros "$img.zero.raw" "$ours"
    same "$img: qemu-img reads every byte zero" "$img.qemu.raw" "$img.zero.raw"
    img.vmdk "$img" read >"$img.ours.raw"
    same "$img: we read every byte zero" "$img.ours.raw" "$img.zero.raw"
done

# The created image is writable, and the oracle reads back the bytes.
head -c 4096 /dev/urandom >in.bin
img.vmdk created-8M.vmdk write --offset 1048576 <in.bin >write.json
check "a write into a created image exits 0" test $? -eq 0
check "qemu-img check accepts the image after our write" qemu-img check -q -f vmdk created-8M.vmdk
qemu-img convert -f vmdk -O raw created-8M.vmdk written.raw
zeros written.want 8388608
dd if=in.bin of=written.want bs=512 seek=2048 conv=notrunc 2>/dev/null
same "qemu-img reads exactly the bytes we wrote" written.raw written.want

# The rounded size is reported, and --text says it was rounded.
img.vmdk rounded.vmdk create 1 --text >rounded.txt
check "create 1 exits 0" test $? -eq 0
img.vmdk rounded.vmdk info >rounded.json
jq_check "a sub-sector size rounds up to 512 bytes" '.virtual_size == 512' rounded.json
check "--text says the size was rounded up" grep -q 'rounded up' rounded.txt

# An existing file is not replaced without --force.
cp created-8M.vmdk keep.vmdk
cp keep.vmdk keep.before
expect_error "create over an existing file" 1 img.vmdk keep.vmdk create 16M
same "the refused create left the file as it was" keep.vmdk keep.before
img.vmdk keep.vmdk create 16M --force >forced.json
check "create --force exits 0" test $? -eq 0
jq_check "create --force replaces it" '.virtual_size == 16777216' forced.json

# Sizes that cannot be are the caller's mistake: status 2.
expect_error "a zero size" 2 img.vmdk bad.vmdk create 0
expect_error "a size too large to parse" 2 img.vmdk bad.vmdk create 99999999999T
expect_error "a size that is not a byte count" 2 img.vmdk bad.vmdk create plenty
check "no refused create made a file" test ! -e bad.vmdk

finish

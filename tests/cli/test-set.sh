# `set dirty true|false` changes the header's uncleanShutdown byte and
# nothing else. qemu-img still reads the image, reports its VMDK dirty-flag
# false (qemu-img does not surface uncleanShutdown there), qemu-img check
# finds no errors, and every refusal leaves the image byte-identical.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1
qemu-img create -q -f vmdk -o subformat=monolithicSparse disk.vmdk 8M
qemu-io -f vmdk -c "write -P 0x42 0 65536" disk.vmdk >/dev/null
cp disk.vmdk clean.vmdk

# set dirty true: only byte 72 changes, and our reader reports it dirty.
img.vmdk disk.vmdk set dirty true >dirty.json
check "set dirty true exits 0" test $? -eq 0
jq_check "set dirty true reports dirty" '.dirty == true' dirty.json
got="$(img.vmdk disk.vmdk get dirty --text)"
check "get dirty --text is true (got '$got')" test "$got" = "true"
qemu-img info -f vmdk --output=json disk.vmdk >qemu-dirty.json
jq_check "qemu-img still reads the dirty image as vmdk" '.format == "vmdk"' qemu-dirty.json
jq_check "qemu-img reports its VMDK dirty-flag false (uncleanShutdown is not exposed)" \
    '."dirty-flag" == false' qemu-dirty.json
check "qemu-img check finds no errors on the dirty image" qemu-img check -q -f vmdk disk.vmdk
cp clean.vmdk expected-dirty.vmdk
printf '\001' | dd of=expected-dirty.vmdk bs=1 seek=72 conv=notrunc 2>/dev/null
same "set dirty true changed only uncleanShutdown" disk.vmdk expected-dirty.vmdk

# set dirty false: the byte returns to zero, and nothing else changed.
img.vmdk disk.vmdk set dirty false >clean.json
check "set dirty false exits 0" test $? -eq 0
jq_check "set dirty false reports clean" '.dirty == false' clean.json
got="$(img.vmdk disk.vmdk get dirty --text)"
check "get dirty --text is false (got '$got')" test "$got" = "false"
qemu-img info -f vmdk --output=json disk.vmdk >qemu-clean.json
jq_check "qemu-img reports dirty-flag false" '."dirty-flag" == false' qemu-clean.json
check "qemu-img check finds no errors after clearing the flag" qemu-img check -q -f vmdk disk.vmdk
same "set dirty false left the image as it started" disk.vmdk clean.vmdk

# Unknown keys, malformed values and virtual_size are usage errors;
# backing is refused by name as not implemented.
expect_error "an unknown key" 2 img.vmdk disk.vmdk set colour blue
expect_error "a malformed dirty value" 2 img.vmdk disk.vmdk set dirty maybe
expect_error "virtual_size belongs to resize" 2 img.vmdk disk.vmdk set virtual_size 20G
expect_error "backing is still refused" 3 img.vmdk disk.vmdk set backing base.vmdk
jq_check "the backing refusal remains not implemented" \
    '(.error | startswith("not implemented")) and (.error | contains("backing"))' error.json
same "no refused set changed the image" disk.vmdk clean.vmdk

# A read-only image file is refused, not written behind its mode.
cp clean.vmdk locked.vmdk
chmod 0444 locked.vmdk
cp locked.vmdk locked.before
expect_error "a read-only image file" 1 img.vmdk locked.vmdk set dirty true
same "the read-only image is as it was" locked.vmdk locked.before
chmod 0644 locked.vmdk

# A streamOptimized image refuses set and is left as it was.
qemu-img convert -f vmdk -O vmdk -o subformat=streamOptimized clean.vmdk stream.vmdk
cp stream.vmdk stream.before
expect_error "a streamOptimized image" 3 img.vmdk stream.vmdk set dirty true
same "the streamOptimized image is as it was" stream.vmdk stream.before

finish

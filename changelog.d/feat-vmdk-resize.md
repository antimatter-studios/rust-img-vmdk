### Added

- `VmdkReader::resize` and `img.vmdk resize` grow or shrink a `monolithicSparse` image, rounding the size up to a whole 512-byte sector and reporting the resulting `virtual_size` in the info envelope.
- Growing past the old grain directory coverage allocates the additional grain tables and directory entries, keeping the redundant directory and redundant grain tables in step with the primary.
- Shrinking an image whose removed tail has no allocated grains clears zeroed-grain markers, leaves the first `new_size` bytes identical and is accepted by `qemu-img`; shrinking over allocated grains is refused without changing the image.

### Changed

- `img.vmdk resize` no longer answers `not implemented`; a zero or unrepresentable size is refused without changing the image, and a `streamOptimized` image or read-only file is refused untouched.
- Resize updates the descriptor extent within its declared region, raises `uncleanShutdown` and bumps `CID` as writes do, and keeps the data, table-entry, directory-entry order with redundant copies first.

- `VmdkReader::header` and `descriptor` return owned values so a resize can report the updated header and extent, and `Error` gains `ShrinkWouldDiscard`; the minor version moves for the public-API break.

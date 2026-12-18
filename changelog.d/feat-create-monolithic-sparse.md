### Added

- `VmdkReader::create` and `img.vmdk create` write an empty `monolithicSparse` image in the layout `qemu-img` reads, with the size rounded up to a whole sector and `--force` to replace an existing file.
### Changed

- `img.vmdk create` no longer answers `not implemented`; `resize` and `set` still do.

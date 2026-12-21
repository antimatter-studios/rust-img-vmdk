### Added

- `VmdkReader::set_dirty` and `img.vmdk set dirty true|false` change only the header's `uncleanShutdown` byte, flush it, and leave the rest of the image as it was; unknown keys and malformed values are refused as usage errors, and `set backing` and `resize` still answer `not implemented`.

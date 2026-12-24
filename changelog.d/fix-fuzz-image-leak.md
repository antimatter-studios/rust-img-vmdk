### Fixed

- **Dropping a `VmdkReader` releases its header and descriptor.** Since 0.8.0
  every successful open leaked both, and every flush after a write leaked
  another header (#205).

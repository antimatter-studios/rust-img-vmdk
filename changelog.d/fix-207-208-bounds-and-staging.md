### Fixed

- **Stream-optimized grain metadata is bounded by the image before it is read.**
  A tiny crafted image declaring a 1 GiB grain is refused at open with a clean
  error, and compressed-grain buffers allocate fallibly instead of aborting.
- **`img.vmdk read -o` stages through a private temporary file.** The output no
  longer follows or clobbers a predictable `.partial` path, and an output that
  aliases the source image is refused.

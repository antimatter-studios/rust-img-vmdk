### Fixed
- Reading or salvaging a stream-optimized image no longer holds a whole compressed grain and its whole record in memory, which for a 1 GiB grain took about 2 GiB. Records are read and inflated 64 KiB at a time, only a grain of up to 4 MiB is kept inflated, and the same grains are refused, damage past the bytes asked for included.
- A grain larger than 4 MiB is now inflated again as far as each read needs: reading forward goes on from where the last read stopped, and reading backward within it starts the grain again.

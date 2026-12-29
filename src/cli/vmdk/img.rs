//! `img.vmdk <image> <verb>`: an errand inside a VMDK disk image, without
//! a hypervisor.
//!
//! The verbs are the shared set for disk images: `info`/`get`, `read`,
//! `write`, `create`, `resize`, `set`. Metadata is JSON (or `--text`); the
//! guest's bytes are raw. `read` with no range streams the whole virtual
//! disk, so converting to a raw image is reading it. A verb the library
//! cannot do still exists and answers `not implemented` with exit status
//! 3, so a script moved between formats fails loudly instead of meaning
//! something else.
//!
//! WHAT THE LIBRARY OPENS: a single-file sparse extent, `monolithicSparse`
//! or `streamOptimized`. Every other layout -- flat, split, a VMFS extent,
//! a child with a parent -- is refused by the library at open with the
//! create type named, and this tool passes that on as `not implemented`.

use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use clap::{value_parser, Arg, ArgAction, ArgMatches, Command as Cmd};
use img_vmdk::VmdkReader;

use fs_core::cli::{CliError, Json, Outcome, Tool};

pub const TOOL: Tool = Tool {
    name: "img.vmdk",
    verb: "img",
    section: 1,
    usage_exit: fs_core::cli::output::EXIT_USAGE,
    about: "Report, read and write a VMDK disk image without a hypervisor",
    command,
    run,
};

/// The canonical keys every `img.<fmt>` answers, in the shared order.
/// The format's own fields are nested under `vmdk`.
pub const KEYS: &[&str] = &[
    "format",
    "virtual_size",
    "block_size",
    "backing",
    "dirty",
    "vmdk",
];

/// How much of the guest is moved at a time.
const CHUNK: usize = 1 << 20;

fn command() -> Cmd {
    Cmd::new("img.vmdk")
        .about("Report, read and write a VMDK disk image without a hypervisor")
        .long_about(
            "Work inside a VMDK disk image directly: single-file monolithicSparse and \
             streamOptimized images, zeroed-grain markers, redundant grain directories; no \
             hypervisor and no conversion tool. Flat, split and VMFS layouts, and a child \
             image with a parent, answer `not implemented` naming what the image is.\n\n\
             Metadata is JSON on stdout (--text for people); `read` writes the guest's raw \
             bytes, the whole virtual disk when no range is given, so converting to a raw \
             image is reading it. A failure is {\"error\": \"...\", \"code\": N} on stderr, \
             N being the exit status: 1 failed, 2 wrong command line, 3 not implemented.",
        )
        .arg(
            Arg::new("image")
                .value_name("IMAGE")
                .help("The VMDK image file")
                .value_parser(value_parser!(OsString))
                .required(true),
        )
        .args(fs_core::cli::format_args().map(|a| a.global(true)))
        .subcommand_required(true)
        .subcommand(key_command(
            "info",
            "Report the image's properties, or one of them",
        ))
        .subcommand(key_command(
            "get",
            "The same as info: every property, or one of them",
        ))
        .subcommand(
            Cmd::new("read")
                .about("Write the guest's bytes to stdout, or to a file with -o: the whole disk, or a range")
                .arg(byte_count("offset", "Where to start, in the guest (default 0)"))
                .arg(byte_count(
                    "length",
                    "How many bytes (default: to the end of the virtual disk)",
                ))
                .arg(
                    Arg::new("output")
                        .short('o')
                        .long("output")
                        .value_name("FILE")
                        .value_parser(value_parser!(OsString))
                        .help("Write here instead of stdout (zero runs are left sparse)"),
                )
                .after_help(
                    "Examples:\n  img.vmdk disk.vmdk read -o disk.raw\n  \
                     img.vmdk disk.vmdk read --offset 0 --length 512 | xxd\n  \
                     img.vmdk disk.vmdk read --offset 1M --length 64K > chunk.bin\n\n\
                     Grains never written, and grains marked zeroed, read as zeros; a \
                     streamOptimized image's grains are inflated: the bytes are the ones the \
                     guest sees.",
                ),
        )
        .subcommand(
            Cmd::new("write")
                .about("Write the bytes on stdin into the guest at an offset")
                .arg(byte_count("offset", "Where to write, in the guest").required(true))
                .after_help(
                    "Examples:\n  img.vmdk disk.vmdk write --offset 0 < mbr.bin\n  \
                     img.vmdk src.vmdk read | img.vmdk dst.vmdk write --offset 0\n  \
                     printf 'hello' | img.vmdk disk.vmdk write --offset 1M\n\n\
                     Input that would run past the end of the virtual disk is refused before \
                     anything is written. Grains and grain tables are allocated as the write \
                     needs, and both grain directories are kept in step. A streamOptimized \
                     image answers `not implemented` (exit 3): its grains are compressed and \
                     cannot be rewritten in place.",
                ),
        )
        .subcommand(
            Cmd::new("create")
                .about("Create a new, empty monolithicSparse image")
                .arg(
                    Arg::new("size")
                        .value_name("SIZE")
                        .required(true)
                        .value_parser(super::size::parse),
                )
                .arg(
                    Arg::new("force")
                        .long("force")
                        .action(ArgAction::SetTrue)
                        .help("Replace IMAGE if it already exists"),
                )
                .after_help(
                    "Examples:\n  img.vmdk new.vmdk create 64M\n  \
                     img.vmdk disk.vmdk create 20G --force\n\n\
                     Creates a monolithicSparse image with 64 KiB grains and no allocated \
                     grains; a size that is not a whole sector is rounded up, as qemu-img \
                     rounds it. An existing file is not replaced without --force.",
                ),
        )
        .subcommand(
            Cmd::new("set")
                .about("Change a property of the image")
                .arg(Arg::new("key").value_name("KEY").required(true))
                .arg(Arg::new("value").value_name("VALUE").required(true))
                .after_help(
                    "Examples:\n  img.vmdk disk.vmdk set dirty true\n  \
                     img.vmdk disk.vmdk set dirty false\n\n\
                     Supported keys: dirty (true or false), the header's \
                     uncleanShutdown marker. Only that byte changes; the image is \
                     otherwise left as it was. `virtual_size` is changed by `resize`; \
                     `backing` answers `not implemented` (exit 3). An unknown key or \
                     a malformed value is a usage error (exit 2).",
                ),
        )
        .subcommand(
            Cmd::new("resize")
                .about("Grow or shrink the virtual disk")
                .arg(
                    Arg::new("size")
                        .value_name("SIZE")
                        .required(true)
                        .value_parser(super::size::parse),
                )
                .after_help(
                    "Examples:\n  img.vmdk disk.vmdk resize 20G\n  \
                     img.vmdk disk.vmdk resize 4M\n\n\
                     The size is rounded up to a whole 512-byte sector, as create \
                     and qemu-img round it. Growing past the old grain directory \
                     allocates the additional grain tables and directory entries, in \
                     the redundant copies too. Shrinking over an allocated grain in \
                     the removed tail is refused without changing the image, and the \
                     descriptor extent is rewritten inside its declared region.",
                ),
        )
        .after_help(
            "Examples:\n  img.vmdk disk.vmdk info\n  \
             img.vmdk disk.vmdk get virtual_size --text\n  \
             img.vmdk disk.vmdk read -o disk.raw\n  \
             img.vmdk disk.vmdk read --offset 0 --length 512 | xxd",
        )
}

fn byte_count(id: &'static str, help: &'static str) -> Arg {
    Arg::new(id)
        .long(id)
        .value_name("BYTES")
        .help(help)
        .value_parser(super::size::parse)
}

fn key_command(name: &'static str, about: &'static str) -> Cmd {
    Cmd::new(name)
        .about(about)
        .arg(
            Arg::new("key")
                .value_name("KEY")
                .help(format!("One of: {} (or vmdk.<field>)", KEYS.join(", "))),
        )
        .after_help(format!(
            "Examples:\n  img.vmdk disk.vmdk {name}\n  \
             img.vmdk disk.vmdk {name} virtual_size --text\n  \
             img.vmdk disk.vmdk {name} vmdk.create_type"
        ))
}

fn run(matches: &ArgMatches) -> Result<Outcome, CliError> {
    let image = Path::new(
        matches
            .get_one::<OsString>("image")
            .expect("clap requires the image"),
    );
    let (verb, sub) = matches.subcommand().expect("clap requires a verb");
    match verb {
        "info" | "get" => get(image, sub.get_one::<String>("key").map(String::as_str)),
        "read" => read(
            image,
            sub.get_one::<u64>("offset").copied(),
            sub.get_one::<u64>("length").copied(),
            sub.get_one::<OsString>("output").map(PathBuf::from),
        ),
        "write" => write(
            image,
            *sub.get_one::<u64>("offset")
                .expect("clap requires the offset"),
        ),
        "create" => create(
            image,
            *sub.get_one::<u64>("size").expect("clap requires the size"),
            sub.get_flag("force"),
        ),
        "set" => set(
            image,
            sub.get_one::<String>("key").expect("clap requires the key"),
            sub.get_one::<String>("value")
                .expect("clap requires the value"),
        ),
        "resize" => resize(
            image,
            *sub.get_one::<u64>("size").expect("clap requires the size"),
        ),
        other => unreachable!("clap knows no verb {other}"),
    }
}

/// The library's refusal of something the image is — a flat, split or
/// VMFS layout, a child image with a parent — is a verb this tool cannot
/// do (exit 3); anything else failed.
fn vmdk_error(image: &Path, e: img_vmdk::Error) -> CliError {
    match e {
        img_vmdk::Error::Unsupported(_) => {
            CliError::not_implemented(format!("{}: {e}", image.display()))
        }
        other => CliError::failed(format!("{}: {other}", image.display())),
    }
}

/// The image, opened read-only: nothing `info` or `read` does writes it.
fn open(image: &Path) -> Result<VmdkReader, CliError> {
    VmdkReader::open(image).map_err(|e| vmdk_error(image, e))
}

/// The envelope: the shared keys first, the format's own under `vmdk`.
fn envelope(r: &VmdkReader) -> Json {
    let h = r.header();
    let d = r.descriptor();
    Json::object([
        ("format", Json::from("vmdk")),
        ("virtual_size", Json::from(r.virtual_size())),
        ("block_size", Json::from(r.grain_size_bytes())),
        // A child image (one naming a parent) is refused at open, so every
        // image this reports on stands alone.
        ("backing", Json::Null),
        // `uncleanShutdown`: a writer raised it and did not get to lower
        // it, so the image may be half-written.
        ("dirty", Json::from(h.unclean_shutdown != 0)),
        (
            "vmdk",
            Json::object([
                ("create_type", Json::from(d.create_type.as_str())),
                ("version", Json::from(h.version)),
                (
                    "compression",
                    Json::from(if h.is_stream_optimized() {
                        "deflate"
                    } else {
                        "none"
                    }),
                ),
                ("zeroed_grain", Json::from(h.uses_zeroed_grain_marker())),
                (
                    "redundant_grain_directory",
                    Json::from(h.has_redundant_grain_directory()),
                ),
                ("grain_table_entries", Json::from(h.num_gtes_per_gt)),
                ("extents", Json::from(d.extents.len() as u64)),
            ]),
        ),
    ])
}

fn get(image: &Path, key: Option<&str>) -> Result<Outcome, CliError> {
    let reader = open(image)?;
    let all = envelope(&reader);
    let Some(key) = key else {
        return Ok(Outcome::report(all));
    };
    let mut value = Some(&all);
    for part in key.split('.') {
        value = value.and_then(|v| v.get(part));
    }
    let Some(value) = value else {
        return Err(CliError::usage(format!(
            "no key {key:?}; the keys are {} (and vmdk.<field>)",
            KEYS.join(", ")
        )));
    };
    let text = value.to_text();
    Ok(Outcome::report(Json::object([(key, value.clone())])).with_text(text))
}

/// The range a `read` covers: `offset` (default 0) for `length` bytes
/// (default: to the end), refused whole if any of it is past the end, so
/// nothing is written for a range that cannot be served.
fn range(size: u64, offset: Option<u64>, length: Option<u64>) -> Result<(u64, u64), CliError> {
    let offset = offset.unwrap_or(0);
    if offset > size {
        return Err(CliError::failed(format!(
            "--offset {offset} is past the end of the {size}-byte virtual disk"
        )));
    }
    let length = length.unwrap_or(size - offset);
    if offset.checked_add(length).is_none_or(|end| end > size) {
        return Err(CliError::failed(format!(
            "{length} bytes at {offset} run past the end of the {size}-byte virtual disk"
        )));
    }
    Ok((offset, length))
}

/// Stream the guest's bytes. Each chunk is read before it is written, so
/// an image that turns out unreadable part-way stops with status 1; what
/// can be refused up front (no image, a range past the end) is refused
/// before a byte is written. `-o FILE` stages through a private temporary
/// file with an unpredictable name in FILE's directory and persists it
/// atomically, so FILE is never left half written, a predictable
/// `.partial` path is never followed, and runs of zeros are skipped so a
/// mostly empty disk makes a sparse file.
fn read(
    image: &Path,
    offset: Option<u64>,
    length: Option<u64>,
    output: Option<PathBuf>,
) -> Result<Outcome, CliError> {
    let r = &open(image)?;
    let (offset, length) = range(r.virtual_size(), offset, length)?;
    let mut buf = vec![0u8; CHUNK];
    match output {
        None => {
            let mut out = std::io::stdout().lock();
            let mut at = offset;
            let end = offset + length;
            while at < end {
                let n = CHUNK.min((end - at) as usize);
                r.read_at(at, &mut buf[..n])
                    .map_err(|e| vmdk_error(image, e))?;
                if let Err(e) = out.write_all(&buf[..n]) {
                    // A closed pipe (`| head -c 512`) is the reader's
                    // choice, not a failure.
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        return Ok(Outcome::done());
                    }
                    return Err(CliError::failed(format!("write stdout: {e}")));
                }
                at += n as u64;
            }
            if let Err(e) = out.flush() {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(CliError::failed(format!("write stdout: {e}")));
                }
            }
        }
        Some(dest) => {
            if same_file_or_path(image, &dest) {
                return Err(CliError::failed(format!(
                    "{}: the output aliases the image being read",
                    dest.display()
                )));
            }
            let parent = dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut temp = tempfile::Builder::new()
                .prefix(".img.vmdk-partial-")
                .tempfile_in(parent)
                .map_err(|e| CliError::failed(format!("write {}: {e}", dest.display())))?;
            let partial = temp.path().to_path_buf();
            let io =
                |e: std::io::Error| CliError::failed(format!("write {}: {e}", partial.display()));
            {
                let f = temp.as_file_mut();
                let mut at = offset;
                let end = offset + length;
                while at < end {
                    let n = CHUNK.min((end - at) as usize);
                    r.read_at(at, &mut buf[..n])
                        .map_err(|e| vmdk_error(image, e))?;
                    if buf[..n].iter().all(|b| *b == 0) {
                        f.seek(SeekFrom::Current(n as i64)).map_err(io)?;
                    } else {
                        f.write_all(&buf[..n]).map_err(io)?;
                    }
                    at += n as u64;
                }
                // A trailing run of zeros was skipped, not written: the
                // length is set, not implied.
                f.set_len(length).map_err(io)?;
                f.sync_all().map_err(io)?;
            }
            temp.persist(&dest).map_err(|e| {
                CliError::failed(format!("rename to {}: {}", dest.display(), e.error))
            })?;
        }
    }
    Ok(Outcome::done())
}

/// Change one property of the image. Only `dirty true|false` is accepted;
/// `backing` stays not implemented, and `virtual_size` belongs to `resize`.
fn set(image: &Path, key: &str, value: &str) -> Result<Outcome, CliError> {
    let dirty = match key {
        "dirty" => match value {
            "true" => true,
            "false" => false,
            _ => {
                return Err(CliError::usage(format!(
                    "set dirty: {value:?} is not true or false"
                )))
            }
        },
        "backing" => {
            return Err(CliError::not_implemented(
                "set: backing is not implemented: this library refuses child images",
            ))
        }
        "virtual_size" => {
            return Err(CliError::usage(
                "set: virtual_size is changed by resize, not set",
            ))
        }
        other => {
            return Err(CliError::usage(format!(
                "no key {other:?}; set accepts dirty (true or false)"
            )))
        }
    };
    let r = VmdkReader::open_rw(image).map_err(|e| vmdk_error(image, e))?;
    r.set_dirty(dirty).map_err(|e| vmdk_error(image, e))?;
    drop(r);
    let r = open(image)?;
    Ok(Outcome::report(envelope(&r)).with_text(format!("dirty: {dirty}")))
}

/// Create a new, empty monolithicSparse image at `image` and report it.
fn create(image: &Path, size: u64, force: bool) -> Result<Outcome, CliError> {
    if size == 0 {
        return Err(CliError::usage("SIZE 0 is not a positive byte count"));
    }
    let existed = image.exists();
    if existed && !force {
        return Err(CliError::failed(format!(
            "{} already exists; pass --force to replace it",
            image.display()
        )));
    }
    let r = match VmdkReader::create(image, size) {
        Ok(r) => r,
        Err(e) => {
            // Nothing half made is left behind where there was nothing.
            if !existed {
                let _ = std::fs::remove_file(image);
            }
            return Err(vmdk_error(image, e));
        }
    };
    let created = r.virtual_size();
    let mut text = format!(
        "created VMDK monolithicSparse: {created} bytes virtual at {}",
        image.display()
    );
    if created != size {
        text.push_str(&format!(
            " (asked for {size}; rounded up to a whole sector)"
        ));
    }
    Ok(Outcome::report(envelope(&r)).with_text(text))
}

/// Grow or shrink an existing monolithicSparse image and report it.
fn resize(image: &Path, size: u64) -> Result<Outcome, CliError> {
    if size == 0 {
        return Err(CliError::usage("SIZE 0 is not a positive byte count"));
    }
    if size.div_ceil(512).checked_mul(512).is_none() {
        return Err(CliError::usage(
            "SIZE cannot be represented after rounding to a whole sector",
        ));
    }
    let r = VmdkReader::open_rw(image).map_err(|e| vmdk_error(image, e))?;
    r.resize(size).map_err(|e| vmdk_error(image, e))?;
    r.flush().map_err(|e| vmdk_error(image, e))?;
    let resized = r.virtual_size();
    let mut text = format!(
        "resized VMDK monolithicSparse: {resized} bytes virtual at {}",
        image.display()
    );
    if resized != size {
        text.push_str(&format!(
            " (asked for {size}; rounded up to a whole sector)"
        ));
    }
    Ok(Outcome::report(envelope(&r)).with_text(text))
}

/// Stage nonseekable input before writing to the destination. An
/// oversized pipe or a read error must leave the image untouched.
fn spool_input(input: impl Read, room: u64) -> std::io::Result<(std::fs::File, u64)> {
    let mut spool = tempfile::tempfile()?;
    let count = std::io::copy(&mut input.take(room.saturating_add(1)), &mut spool)?;
    spool.rewind()?;
    Ok((spool, count))
}

/// Stdin as a regular file, when it is one.
#[cfg(unix)]
fn stdin_file() -> Option<std::fs::File> {
    use std::os::fd::AsFd;
    let fd = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
    let file = std::fs::File::from(fd);
    file.metadata().ok().filter(|m| m.is_file()).map(|_| file)
}

/// Elsewhere stdin is always read as a pipe. Measured on Windows: a pipe's
/// handle answers `metadata()` as a file of the bytes queued so far, so a
/// pipe would be taken for a file and its length checked before it was full.
#[cfg(not(unix))]
fn stdin_file() -> Option<std::fs::File> {
    None
}

/// Whether `dest` and `image` name the same file, or would once `dest`
/// exists. Asked of the operating system so a symlink or hard link is
/// caught too; a missing destination is compared by its resolved directory
/// and final component.
fn same_file_or_path(image: &Path, dest: &Path) -> bool {
    if let (Ok(image), Ok(dest)) = (
        same_file::Handle::from_path(image),
        same_file::Handle::from_path(dest),
    ) {
        return image == dest;
    }
    let Ok(image) = std::fs::canonicalize(image) else {
        return false;
    };
    let Some(name) = dest.file_name() else {
        return false;
    };
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::canonicalize(parent).is_ok_and(|parent| parent.join(name) == image)
}

/// Whether stdin is the file at `image`: an image written from itself
/// grows as it is read, each cluster it allocates landing where the next
/// read comes from.
/// Asked of the operating system, so another name for the image is caught
/// too, on Windows as on Unix. Stdin that is no file is not the image.
fn stdin_is(image: &Path) -> bool {
    match (
        same_file::Handle::stdin(),
        same_file::Handle::from_path(image),
    ) {
        (Ok(input), Ok(image)) => input == image,
        _ => false,
    }
}

/// A write the library refuses by what the image is (a streamOptimized
/// image, whose grains are compressed and append-only) is a verb it cannot
/// do; anything else failed.
fn write_error(image: &Path, e: img_vmdk::Error) -> CliError {
    match e {
        img_vmdk::Error::Unsupported(why) => {
            CliError::not_implemented(format!("write: {}: {why}", image.display()))
        }
        other => vmdk_error(image, other),
    }
}

/// Write everything on stdin into the guest at `offset`.
///
/// Everything that can be refused is refused before the first byte is
/// written: an image the library will not write, input that would run past
/// the end of the virtual disk, and the image itself redirected onto stdin.
fn write(image: &Path, offset: u64) -> Result<Outcome, CliError> {
    let r = VmdkReader::open_rw(image).map_err(|e| write_error(image, e))?;
    let size = r.virtual_size();
    if offset > size {
        return Err(CliError::failed(format!(
            "--offset {offset} is past the end of the {size}-byte virtual disk"
        )));
    }
    let room = size - offset;
    let stdin_error = |e: std::io::Error| CliError::failed(format!("read stdin: {e}"));
    if stdin_is(image) {
        return Err(CliError::failed(format!(
            "{}: stdin is the image being written",
            image.display()
        )));
    }
    let (input, length) = match stdin_file() {
        Some(mut file) => {
            let len = file.metadata().map_err(stdin_error)?.len();
            let at = file.stream_position().map_err(stdin_error)?;
            let n = len.saturating_sub(at);
            if n > room {
                return Err(CliError::failed(format!(
                    "{n} bytes at {offset} run past the end of the {size}-byte virtual disk"
                )));
            }
            (file, n)
        }
        None => {
            let (spool, length) = spool_input(std::io::stdin().lock(), room)
                .map_err(|e| CliError::failed(format!("stage stdin: {e}")))?;
            if length > room {
                return Err(CliError::failed(format!(
                    "stdin holds more than the {room} bytes from {offset} to the end of the \
                     {size}-byte virtual disk"
                )));
            }
            (spool, length)
        }
    };
    // Stream at most the length just checked, even if a redirected
    // regular file grows while the command is reading it.
    let mut input = input.take(length);
    let mut buf = vec![0u8; CHUNK];
    let mut at = offset;
    loop {
        let got = input.read(&mut buf).map_err(stdin_error)?;
        if got == 0 {
            break;
        }
        r.write_at(at, &buf[..got])
            .map_err(|e| write_error(image, e))?;
        at += got as u64;
    }
    let written = at - offset;
    r.flush().map_err(|e| vmdk_error(image, e))?;
    let report = Json::object([
        ("offset", Json::from(offset)),
        ("bytes", Json::from(written)),
    ]);
    Ok(Outcome::report(report).with_text(format!("wrote {written} bytes at {offset}")))
}

#[cfg(test)]
mod tests {
    #[test]
    fn pipe_staging_reads_in_chunks_and_stops_one_byte_past_capacity() {
        struct CountReads {
            remaining: u64,
            largest_request: usize,
        }

        impl std::io::Read for CountReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.largest_request = self.largest_request.max(buf.len());
                let count = self.remaining.min(buf.len() as u64) as usize;
                self.remaining -= count as u64;
                buf[..count].fill(0x5a);
                Ok(count)
            }
        }

        let room = 8 * super::CHUNK as u64;
        let mut reader = CountReads {
            remaining: room + 9,
            largest_request: 0,
        };
        let (mut staged, length) = super::spool_input(&mut reader, room).unwrap();
        assert_eq!(length, room + 1);
        assert_eq!(reader.remaining, 8);
        assert!(reader.largest_request <= super::CHUNK);
        assert_eq!(staged.metadata().unwrap().len(), length);
        let mut first = [0; 1];
        std::io::Read::read_exact(&mut staged, &mut first).unwrap();
        assert_eq!(first, [0x5a]);
    }

    use super::*;

    #[test]
    fn a_range_defaults_to_the_whole_disk_and_refuses_the_far_side() {
        assert_eq!(range(1000, None, None).ok(), Some((0, 1000)));
        assert_eq!(range(1000, Some(10), None).ok(), Some((10, 990)));
        assert_eq!(range(1000, None, Some(10)).ok(), Some((0, 10)));
        assert_eq!(range(1000, Some(1000), None).ok(), Some((1000, 0)));
        assert!(range(1000, Some(1001), None).is_err());
        assert!(range(1000, Some(990), Some(11)).is_err());
        assert!(range(1000, Some(u64::MAX), Some(2)).is_err());
    }

    #[test]
    fn what_the_library_refuses_is_not_implemented_and_the_rest_failed() {
        let p = Path::new("x.vmdk");
        assert_eq!(
            vmdk_error(p, img_vmdk::Error::Unsupported("a split sparse extent")).code,
            fs_core::cli::output::EXIT_UNSUPPORTED
        );
        assert!(
            vmdk_error(p, img_vmdk::Error::Unsupported("a split sparse extent"))
                .message
                .starts_with("not implemented: x.vmdk: ")
        );
        assert_eq!(
            vmdk_error(p, img_vmdk::Error::NotVmdk).code,
            fs_core::cli::output::EXIT_FAILED
        );
        assert_eq!(
            vmdk_error(p, img_vmdk::Error::Corrupt("grain directory")).code,
            fs_core::cli::output::EXIT_FAILED
        );
    }
}

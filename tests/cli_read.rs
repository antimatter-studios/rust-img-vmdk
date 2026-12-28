//! `img.vmdk read -o` stages through a private temporary file and refuses
//! to overwrite the image it is reading.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use img_vmdk::VmdkReader;

const TOOL: &str = env!("CARGO_BIN_EXE_rust-img-vmdk");
const PAYLOAD: [u8; 512] = [0x5a; 512];

fn img(args: &[&str]) -> Command {
    let mut cmd = Command::new(TOOL);
    cmd.arg("img").args(args);
    cmd
}

fn unique_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "vmdk_cli_read_{}_{}_{}_{tag}",
        std::process::id(),
        stamp,
        n
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn image_in(dir: &Path, name: &str) -> PathBuf {
    let image = dir.join(name);
    let disk = VmdkReader::create(&image, 1024 * 1024).expect("create image");
    disk.write_at(0, &PAYLOAD).expect("write payload");
    disk.flush().expect("flush");
    image
}

fn read_to(image: &Path, dest: &Path) -> Output {
    img(&[
        image.to_str().unwrap(),
        "read",
        "--offset",
        "0",
        "--length",
        "512",
        "-o",
        dest.to_str().unwrap(),
    ])
    .output()
    .unwrap()
}

#[test]
fn read_output_does_not_clobber_a_preexisting_partial_file() {
    let dir = unique_dir("stale");
    let image = image_in(&dir, "disk.vmdk");
    let dest = dir.join("out.raw");
    let partial = dir.join("out.raw.partial");
    std::fs::write(&partial, b"PREEXISTING").unwrap();

    let out = read_to(&image, &dest);
    assert!(
        out.status.success(),
        "read -o failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        common::read_region(&dest, 0, PAYLOAD.len()).as_slice(),
        &PAYLOAD[..]
    );
    assert_eq!(
        common::read_region(&partial, 0, b"PREEXISTING".len()).as_slice(),
        b"PREEXISTING",
        "read -o replaced a pre-existing .partial file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn read_output_does_not_follow_a_preexisting_partial_symlink() {
    let dir = unique_dir("symlink");
    let image = image_in(&dir, "disk.vmdk");
    let dest = dir.join("out.raw");
    let partial = dir.join("out.raw.partial");
    let sentinel = dir.join("sentinel");
    std::fs::write(&sentinel, b"SENTINEL-MUST-SURVIVE").unwrap();
    std::os::unix::fs::symlink(&sentinel, &partial).unwrap();

    let out = read_to(&image, &dest);
    assert!(
        out.status.success(),
        "read -o failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        common::read_region(&sentinel, 0, b"SENTINEL-MUST-SURVIVE".len()).as_slice(),
        b"SENTINEL-MUST-SURVIVE",
        "read -o wrote through the predictable .partial symlink"
    );
    assert_eq!(
        common::read_region(&dest, 0, PAYLOAD.len()).as_slice(),
        &PAYLOAD[..]
    );
    assert!(
        std::fs::symlink_metadata(&partial).is_ok(),
        "read -o removed or replaced the pre-existing symlink"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_refuses_the_image_as_its_own_output() {
    let dir = unique_dir("alias");
    let image = image_in(&dir, "disk.vmdk");
    let before = common::snapshot(&image);

    let out = read_to(&image, &image);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "read -o overwrote the image it was reading"
    );
    assert!(
        stderr.contains("image being read"),
        "refused, but not as an image alias: {stderr}"
    );
    assert_eq!(
        common::first_difference(&before, &image),
        None,
        "the refused read changed the image"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn read_refuses_a_symlink_alias_of_the_image_as_its_output() {
    let dir = unique_dir("alias-symlink");
    let image = image_in(&dir, "disk.vmdk");
    let dest = dir.join("alias.raw");
    std::os::unix::fs::symlink(&image, &dest).unwrap();
    let before = common::snapshot(&image);

    let out = read_to(&image, &dest);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "an output alias wrote successfully");
    assert!(
        stderr.contains("image being read"),
        "refused, but not as an image alias: {stderr}"
    );
    assert_eq!(
        common::first_difference(&before, &image),
        None,
        "the refused read changed the image"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

//! Verify signatures, ABI layout and executable roles independently of filenames.
use super::{ImageKind, Target};
use anyhow::Result as AnyhowResult;
use clap::ValueEnum;
use std::{env, fs::File, io::Cursor};

/// Old header-only checks admitted these four non-images as legitimate artifacts.
#[test]
fn forged_headers_and_truncated_objects_are_not_runnable() {
    let headers = [
        (Target::MacArm, 0x0100000cu32),
        (Target::MacIntel, 0x01000007),
        (Target::LinuxArm, 183),
        (Target::LinuxIntel, 62),
    ];
    for (target, cpu) in headers {
        let mut header = [0; 64];
        if target.linux() {
            header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            header[16..18].copy_from_slice(&3u16.to_le_bytes());
            header[18..20].copy_from_slice(&(cpu as u16).to_le_bytes());
        } else {
            header[..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
            header[4..8].copy_from_slice(&cpu.to_le_bytes());
            header[12..16].copy_from_slice(&2u32.to_le_bytes());
        }
        for size in [0, 32, 63, 64] {
            for kind in [ImageKind::Program, ImageKind::Library] {
                assert!(
                    target
                        .verify(&mut Cursor::new(&header[..size]), kind)
                        .is_err(),
                    "{target:?} {size} {kind:?}"
                );
            }
        }
    }
    for unsupported in [
        "universal-apple-darwin",
        "aarch64-unknown-linux-musl",
        "x86_64-pc-windows-msvc",
        "",
    ] {
        assert!(Target::from_str(unsupported, false).is_err());
    }
}

/// Independent of the host architecture, only the actual executable's platform may match.
#[test]
fn the_running_program_cannot_supply_a_library_or_another_target() -> AnyhowResult<()> {
    let mut binary = File::open(env::current_exe()?)?;
    let mut native = 0;
    for target in Target::value_variants() {
        let program = target.verify(&mut binary, ImageKind::Program);
        if target.native() {
            program?;
            native += 1;
        } else {
            assert!(program.is_err());
        }
        assert!(target.verify(&mut binary, ImageKind::Library).is_err());
        assert_eq!(Target::from_str(target.triple(), false).ok(), Some(*target));
    }
    assert_eq!(native, 1);
    Ok(())
}

/// A legal PIE has a dynamic file type, a mapped entry and an interpreter.
/// The same bytes without that entry are not an executable.
#[test]
fn elf_pie_and_shared_object_require_different_loader_evidence() -> AnyhowResult<()> {
    for (target, machine) in [(Target::LinuxArm, 183u16), (Target::LinuxIntel, 62)] {
        let mut elf = vec![0; 512];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16..18].copy_from_slice(&3u16.to_le_bytes());
        elf[18..20].copy_from_slice(&machine.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&0x4100u64.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..58].copy_from_slice(&[64, 0, 56, 0, 3, 0]);
        for (i, kind, offset, size) in [(0, 1u32, 0u64, 512u64), (1, 3, 304, 8), (2, 2, 320, 32)] {
            let header = &mut elf[64 + i * 56..][..56];
            header[..4].copy_from_slice(&kind.to_le_bytes());
            header[4] = 5;
            header[8..16].copy_from_slice(&offset.to_le_bytes());
            header[16..24].copy_from_slice(&(0x4000 + offset).to_le_bytes());
            header[32..40].copy_from_slice(&size.to_le_bytes());
            header[40..48].copy_from_slice(&size.to_le_bytes());
        }
        elf[304..312].copy_from_slice(b"/ld.so2\0");
        target.verify(&mut Cursor::new(&elf), ImageKind::Program)?;
        assert!(target
            .verify(&mut Cursor::new(&elf), ImageKind::Library)
            .is_err());
        for (byte, wrong) in [
            (4, 1),
            (5, 2),
            (6, 0),
            (7, 9),
            (18, 8),
            (25, 0xff),
            (33, 0xff),
            (54, 54),
            (56, 0),
            (68, 0),
            (97, 0xff),
            (311, b'x'),
        ] {
            let mut copy = elf.clone();
            copy[byte] = wrong;
            assert!(
                target
                    .verify(&mut Cursor::new(&copy), ImageKind::Program)
                    .is_err(),
                "byte {byte}"
            );
        }
        elf[24..32].fill(0);
        elf[120..124].fill(0);
        target.verify(&mut Cursor::new(&elf), ImageKind::Library)?;
        assert!(target
            .verify(&mut Cursor::new(&elf), ImageKind::Program)
            .is_err());
    }
    Ok(())
}

//! Modo raw de punta a punta sobre un Btrfs real con BLOCK_GROUP_TREE.
//!
//! Necesita root y loop devices: `PARTSHIELD_SANDBOX=1 PARTSHIELD_E2E=1 cargo test --test raw_e2e`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use partshield_core::cmd::Session;
use partshield_core::raw::{self, load_from_report};
use partshield_core::report::sign;
use partshield_core::types::{HashAlgo, StepStatus, Verdict, Verification};
use partshield_core::verify::compare::compare_trees;
use partshield_core::{backup_raw, RawOptions};

fn sh(program: &str, args: &[&str]) -> String {
    for a in args {
        assert!(
            !a.starts_with("/dev/") || a.starts_with("/dev/loop"),
            "solo loop devices: {a}"
        );
    }
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Archivo + loop, con desmontaje y liberación garantizados.
struct Loop {
    dev: String,
    mnt: PathBuf,
}

impl Loop {
    fn new(dir: &Path, name: &str, size: u64) -> Self {
        let img = dir.join(format!("{name}.img"));
        fs::File::create(&img).unwrap().set_len(size).unwrap();
        let dev = sh("losetup", &["--find", "--show", img.to_str().unwrap()]);
        let mnt = dir.join(format!("{name}-mnt"));
        fs::create_dir(&mnt).unwrap();
        Loop { dev, mnt }
    }

    fn mount(&self, opts: &str) {
        sh(
            "mount",
            &["-o", opts, &self.dev, self.mnt.to_str().unwrap()],
        );
    }

    fn umount(&self) {
        sh("umount", &[self.mnt.to_str().unwrap()]);
    }
}

impl Drop for Loop {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.mnt).status();
        let _ = Command::new("losetup")
            .arg("--detach")
            .arg(&self.dev)
            .status();
    }
}

fn step(v: &Verification, name: &str) -> StepStatus {
    v.steps.iter().find(|s| s.name == name).unwrap().status
}

#[test]
fn raw_image_backup_verify_restore() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let origin = Loop::new(tmp.path(), "origen", 512 << 20);
    sh(
        "mkfs.btrfs",
        &["-q", "-O", "block-group-tree", "-L", "origen", &origin.dev],
    );
    origin.mount("compress=zstd");
    fs::create_dir(origin.mnt.join("fotos")).unwrap();
    let noise: Vec<u8> = (0..3_000_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    fs::write(origin.mnt.join("fotos/grande.bin"), &noise).unwrap();
    fs::write(origin.mnt.join("notas.txt"), "imagen sector a sector\n").unwrap();
    sh("sync", &[]);

    let dest = tmp.path().join("copias");
    let key = tmp.path().join("clave");
    let opts = RawOptions {
        device: Path::new(&origin.dev),
        dest_dir: &dest,
        scratch_dir: Some(tmp.path()),
        zstd_level: 3,
        hash: HashAlgo::Blake3,
        sign_key: Some(&key),
    };

    // 1. Montado en lectura-escritura: se niega y no deja stream.
    let (refused, _) = backup_raw(&mut Session::new(false), &opts).unwrap();
    assert_eq!(refused.verdict(), Verdict::Invalid);
    assert!(
        refused
            .error
            .as_deref()
            .unwrap()
            .contains("lectura-escritura"),
        "{:?}",
        refused.error
    );
    assert!(refused.artifact.is_none());

    // 2. En solo lectura: copia válida con los cinco pasos.
    sh("mount", &["-o", "remount,ro", origin.mnt.to_str().unwrap()]);
    let (report, report_path) = backup_raw(&mut Session::new(false), &opts).unwrap();
    let v = report.verification.as_ref().unwrap();
    assert_eq!(
        report.verdict(),
        Verdict::Valid,
        "{:?} {:#?}",
        report.error,
        v.steps
    );
    let names: Vec<_> = v.steps.iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        [
            "restaurar",
            "estructura",
            "montaje",
            "comparacion",
            "muestra"
        ]
    );
    assert!(
        report.superblock.is_some(),
        "debe registrar el Btrfs detectado"
    );
    // Informe firmado y en HTML junto al JSON.
    assert!(report.signature.is_some());
    let pk = sign::load_public_key(&key.with_extension("pub")).unwrap();
    let json = fs::read_to_string(&report_path).unwrap();
    sign::verify_signature(&json, &pk).unwrap();
    assert!(json.contains("\"size_bytes\": 536870912"));
    assert!(sign::verify_signature(&json.replace("\"raw\"", "\"raw\" "), &pk).is_ok());
    assert!(json.contains("\"size_bytes\": 536870912"));
    assert!(sign::verify_signature(
        &json.replacen("\"size_bytes\": 536870912", "\"size_bytes\": 536870913", 1),
        &pk
    )
    .is_err());
    let html = fs::read_to_string(report_path.with_extension("html")).unwrap();
    assert!(html.contains("VÁLIDA"));
    let image = report.raw.clone().unwrap();
    assert_eq!(image.size_bytes, 512 << 20);
    let artifact = report.artifact.as_ref().unwrap();
    assert!(
        artifact.compressed_bytes < image.size_bytes / 20,
        "el espacio vacío debe comprimirse"
    );

    // 3. Restaurar en otro loop del mismo tamaño y montarlo: mismos archivos.
    let (stream, loaded) = load_from_report(&report_path).unwrap().unwrap();
    assert_eq!(loaded, image);
    let copy = Loop::new(tmp.path(), "copia", 512 << 20);
    raw::restore_to(
        &mut Session::new(false),
        &stream,
        &image,
        Path::new(&copy.dev),
    )
    .unwrap();
    copy.mount("ro");
    let c = compare_trees(&origin.mnt, &copy.mnt).unwrap();
    assert!(c.identical(), "{:?}", c.differences);
    copy.umount();

    // 4. Un destino más pequeño se rechaza sin escribir.
    let small = Loop::new(tmp.path(), "pequeno", 256 << 20);
    let err = raw::restore_to(
        &mut Session::new(false),
        &stream,
        &image,
        Path::new(&small.dev),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("al menos igual de grande"),
        "{err:#}"
    );

    // 5. El origen cambia después de la copia: la muestra lo detecta.
    origin.umount();
    origin.mount("rw");
    fs::write(origin.mnt.join("notas.txt"), "cambiado después\n").unwrap();
    sh(
        "btrfs",
        &["filesystem", "sync", origin.mnt.to_str().unwrap()],
    );
    origin.umount();
    // Escribir más datos para que el cambio toque bloques muestreados no es
    // determinista; se fuerza tocando el principio, que siempre se muestrea.
    let mut dev = fs::OpenOptions::new()
        .write(true)
        .open(&origin.dev)
        .unwrap();
    std::io::Write::write_all(&mut dev, &[0xAB; 512]).unwrap();
    drop(dev);
    let v = raw::verify(&mut Session::new(false), &stream, &image, tmp.path()).unwrap();
    assert_eq!(v.verdict, Verdict::Invalid);
    assert_eq!(step(&v, "muestra"), StepStatus::Failed);
    assert_eq!(step(&v, "comparacion"), StepStatus::Passed);

    let loops = sh(
        "losetup",
        &["--list", "--noheadings", "--output", "BACK-FILE"],
    );
    // Solo las de este test: otros tests verifican a la vez.
    let mine = format!("{}/partshield-raw-verify", tmp.path().display());
    assert!(!loops.contains(&mine), "{loops}");
}

/// Los sistemas de archivos de un disco entero (EFI, Windows, Linux…) pasan
/// el paso «estructura» con su propio fsck de solo lectura, y la copia sale
/// válida, no «reducida».
#[test]
fn raw_image_checks_structure_of_other_filesystems() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    let have = |p: &str| {
        Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {p}"))
            .output()
            .is_ok_and(|o| o.status.success())
    };
    let cases: [(&str, &[&str], &str); 6] = [
        ("mkfs.ext3", &["-q"], "e2fsck"),
        ("mkfs.ext4", &["-q"], "e2fsck"),
        ("mkfs.vfat", &[], "fsck.vfat"),
        ("mkfs.exfat", &[], "fsck.exfat"),
        ("mkfs.xfs", &["-q"], "xfs_repair"),
        ("mkfs.ntfs", &["-Q", "-q", "-F"], "ntfsfix"),
    ];
    for (mkfs, args, checker) in cases {
        if !have(mkfs) || !have(checker) {
            eprintln!("omitido {mkfs}: falta {mkfs} o {checker}");
            continue;
        }
        let tmp = tempfile::tempdir().unwrap();
        let origin = Loop::new(tmp.path(), "origen", 320 << 20);
        let mut a = args.to_vec();
        a.push(&origin.dev);
        sh(mkfs, &a);
        let mounted = Command::new("mount")
            .arg(&origin.dev)
            .arg(&origin.mnt)
            .status()
            .is_ok_and(|st| st.success());
        if !mounted {
            eprintln!("omitido {mkfs}: este kernel no lo monta");
            continue;
        }
        fs::write(origin.mnt.join("nota.txt"), "hola\n").unwrap();
        sh("sync", &[]);
        origin.umount();

        let dest = tmp.path().join("copias");
        let (report, _) = backup_raw(
            &mut Session::new(false),
            &RawOptions {
                device: Path::new(&origin.dev),
                dest_dir: &dest,
                scratch_dir: Some(tmp.path()),
                zstd_level: 3,
                hash: HashAlgo::Blake3,
                sign_key: None,
            },
        )
        .unwrap();
        let v = report.verification.as_ref().unwrap();
        assert_eq!(
            step(v, "estructura"),
            StepStatus::Passed,
            "{mkfs}: {:#?}",
            v.steps
        );
        assert_eq!(report.verdict(), Verdict::Valid, "{mkfs}: {:#?}", v.steps);
    }
}

/// ext3 y ext4, de punta a punta: copia válida con los cinco pasos, y
/// restaurada en otro dispositivo queda idéntica bit a bit, pasa `e2fsck` y
/// se monta con los mismos archivos.
#[test]
fn ext3_and_ext4_backup_verify_and_restore() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    for fs_name in ["ext3", "ext4"] {
        let tmp = tempfile::tempdir().unwrap();
        let origin = Loop::new(tmp.path(), "origen", 256 << 20);
        sh(
            &format!("mkfs.{fs_name}"),
            &["-q", "-L", "datos", &origin.dev],
        );
        origin.mount("rw");
        fs::create_dir(origin.mnt.join("docs")).unwrap();
        let noise: Vec<u8> = (0..2_000_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        fs::write(origin.mnt.join("docs/grande.bin"), &noise).unwrap();
        fs::write(origin.mnt.join("nota.txt"), "hola\n").unwrap();
        origin.umount();
        assert_eq!(
            raw::ext_state(Path::new(&origin.dev)),
            raw::ExtState::Clean,
            "{fs_name}"
        );

        let dest = tmp.path().join("copias");
        let (report, report_path) = backup_raw(
            &mut Session::new(false),
            &RawOptions {
                device: Path::new(&origin.dev),
                dest_dir: &dest,
                scratch_dir: Some(tmp.path()),
                zstd_level: 3,
                hash: HashAlgo::Blake3,
                sign_key: None,
            },
        )
        .unwrap();
        let v = report.verification.as_ref().unwrap();
        assert_eq!(
            report.verdict(),
            Verdict::Valid,
            "{fs_name}: {:?} {:#?}",
            report.error,
            v.steps
        );
        for name in [
            "restaurar",
            "estructura",
            "montaje",
            "comparacion",
            "muestra",
        ] {
            assert_eq!(step(v, name), StepStatus::Passed, "{fs_name} {name}");
        }

        let (stream, image) = load_from_report(&report_path).unwrap().unwrap();
        let copy = Loop::new(tmp.path(), "copia", 256 << 20);
        let digest = raw::restore_to(
            &mut Session::new(false),
            &stream,
            &image,
            Path::new(&copy.dev),
        )
        .unwrap();
        assert_eq!(digest, image.content_digest, "{fs_name}");
        sh("e2fsck", &["-f", "-n", &copy.dev]);
        origin.mount("ro");
        copy.mount("ro");
        let c = compare_trees(&origin.mnt, &copy.mnt).unwrap();
        assert!(c.identical(), "{fs_name}: {:?}", c.differences);
        assert_eq!(
            fs::read(copy.mnt.join("docs/grande.bin")).unwrap(),
            noise,
            "{fs_name}"
        );
        copy.umount();
        origin.umount();
    }
}

/// Un ext3 o ext4 que no se cerró (Linux hibernado, colgado o apagado a la
/// fuerza) tiene el diario pendiente. La copia es fiel, pero nunca sale
/// válida ni se da por rota: «estructura» se omite y explica cómo cerrarlo,
/// y el montaje se hace sin repetir el diario.
#[test]
fn raw_image_of_unclean_ext_is_never_valid_nor_invalid() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    for fs_name in ["ext3", "ext4"] {
        let tmp = tempfile::tempdir().unwrap();
        // Se copia el archivo de imagen con el sistema montado: es lo que
        // queda en el disco cuando el equipo se apaga sin desmontar.
        let live = Loop::new(tmp.path(), "vivo", 128 << 20);
        sh(&format!("mkfs.{fs_name}"), &["-q", &live.dev]);
        live.mount("rw");
        fs::write(live.mnt.join("nota.txt"), "hola\n").unwrap();
        sh("sync", &[]);
        let unclean = tmp.path().join("origen.img");
        sh(
            "cp",
            &[
                "--sparse=always",
                tmp.path().join("vivo.img").to_str().unwrap(),
                unclean.to_str().unwrap(),
            ],
        );
        live.umount();
        let dev = sh("losetup", &["--find", "--show", unclean.to_str().unwrap()]);
        let origin = Loop {
            dev,
            mnt: tmp.path().join("origen-mnt"),
        };
        fs::create_dir(&origin.mnt).unwrap();
        assert!(
            matches!(
                raw::ext_state(Path::new(&origin.dev)),
                raw::ExtState::NotClean(_)
            ),
            "{fs_name}"
        );
        let before = fs::read(&unclean).unwrap();

        let dest = tmp.path().join("copias");
        let (report, _) = backup_raw(
            &mut Session::new(false),
            &RawOptions {
                device: Path::new(&origin.dev),
                dest_dir: &dest,
                scratch_dir: Some(tmp.path()),
                zstd_level: 3,
                hash: HashAlgo::Blake3,
                sign_key: None,
            },
        )
        .unwrap();
        let v = report.verification.as_ref().unwrap();
        assert_eq!(
            report.verdict(),
            Verdict::Reduced,
            "{fs_name}: {:?} {:#?}",
            report.error,
            v.steps
        );
        assert_eq!(step(v, "estructura"), StepStatus::Skipped, "{fs_name}");
        let why = &v
            .steps
            .iter()
            .find(|s| s.name == "estructura")
            .unwrap()
            .detail;
        assert!(why.contains("diario"), "{fs_name}: {why}");
        assert_eq!(step(v, "montaje"), StepStatus::Passed, "{fs_name}");
        let how = &v.steps.iter().find(|s| s.name == "montaje").unwrap().detail;
        assert!(how.contains("noload"), "{fs_name}: {how}");
        assert_eq!(step(v, "comparacion"), StepStatus::Passed, "{fs_name}");
        // El origen no se ha tocado: ni la copia ni las comprobaciones
        // repiten su diario.
        assert_eq!(fs::read(&unclean).unwrap(), before, "{fs_name}");
    }
}

/// Sin diario (ext2, o ext4 creado sin él), un cierre a medias solo deja
/// una señal: falta la marca de desmontaje limpio. Aunque `e2fsck` y el
/// montaje pasen, la copia no sale válida: «estructura» queda omitida y
/// dice por qué.
#[test]
fn raw_image_of_ext_without_journal_not_unmounted_is_never_valid() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    let cases: [(&str, &[&str]); 2] = [
        ("mkfs.ext2", &["-q"]),
        ("mkfs.ext4", &["-q", "-O", "^has_journal"]),
    ];
    for (mkfs, args) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let origin = Loop::new(tmp.path(), "origen", 128 << 20);
        let mut a = args.to_vec();
        a.push(&origin.dev);
        sh(mkfs, &a);
        origin.mount("rw");
        fs::write(origin.mnt.join("nota.txt"), "hola\n").unwrap();
        origin.umount();
        assert_eq!(
            raw::ext_state(Path::new(&origin.dev)),
            raw::ExtState::Clean,
            "{mkfs}"
        );
        // Lo que deja el kernel mientras está montado en escritura, y lo
        // que queda si el equipo se apaga entonces: sin la marca.
        sh("debugfs", &["-w", "-R", "ssv state 0", &origin.dev]);
        assert!(
            matches!(
                raw::ext_state(Path::new(&origin.dev)),
                raw::ExtState::NotClean(_)
            ),
            "{mkfs}"
        );

        let dest = tmp.path().join("copias");
        let (report, _) = backup_raw(
            &mut Session::new(false),
            &RawOptions {
                device: Path::new(&origin.dev),
                dest_dir: &dest,
                scratch_dir: Some(tmp.path()),
                zstd_level: 3,
                hash: HashAlgo::Blake3,
                sign_key: None,
            },
        )
        .unwrap();
        let v = report.verification.as_ref().unwrap();
        assert_eq!(
            report.verdict(),
            Verdict::Reduced,
            "{mkfs}: {:?} {:#?}",
            report.error,
            v.steps
        );
        assert_eq!(step(v, "estructura"), StepStatus::Skipped, "{mkfs}");
        let why = &v
            .steps
            .iter()
            .find(|s| s.name == "estructura")
            .unwrap()
            .detail;
        assert!(
            why.contains("no encontró errores") && why.contains("no se desmontó"),
            "{mkfs}: {why}"
        );
        assert_eq!(step(v, "montaje"), StepStatus::Passed, "{mkfs}");
        let how = &v.steps.iter().find(|s| s.name == "montaje").unwrap().detail;
        assert!(!how.contains("noload"), "{mkfs}: {how}");
        assert_eq!(step(v, "comparacion"), StepStatus::Passed, "{mkfs}");
    }
}

/// Windows hibernado o apagado con el inicio rápido deja `hiberfil.sys` con
/// la marca «hibr». La copia es fiel, pero nunca sale válida: «estructura»
/// se omite y explica cómo cerrarlo.
#[test]
fn raw_image_of_hibernated_ntfs_is_never_valid() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    let have = |p: &str| {
        Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {p}"))
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !have("mkfs.ntfs") || !have("ntfs-3g.probe") {
        eprintln!("omitido: falta ntfs-3g");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let origin = Loop::new(tmp.path(), "origen", 200 << 20);
    sh("mkfs.ntfs", &["-Q", "-q", "-F", &origin.dev]);
    sh(
        "mount",
        &["-t", "ntfs-3g", &origin.dev, origin.mnt.to_str().unwrap()],
    );
    let mut hiber = b"hibr".to_vec();
    hiber.resize(8192, 0);
    fs::write(origin.mnt.join("hiberfil.sys"), hiber).unwrap();
    origin.umount();

    // La sonda sola, sobre el origen en lectura-escritura: lo detecta y no
    // cambia ni un byte.
    let before = sh("sha256sum", &[&origin.dev]);
    let state = raw::ntfs_state(&mut Session::new(false), Path::new(&origin.dev));
    assert!(matches!(state, raw::NtfsState::NotClean(_)), "{state:?}");
    assert_eq!(
        sh("sha256sum", &[&origin.dev]),
        before,
        "la sonda tocó el origen"
    );

    let dest = tmp.path().join("copias");
    let (report, _) = backup_raw(
        &mut Session::new(false),
        &RawOptions {
            device: Path::new(&origin.dev),
            dest_dir: &dest,
            scratch_dir: Some(tmp.path()),
            zstd_level: 3,
            hash: HashAlgo::Blake3,
            sign_key: None,
        },
    )
    .unwrap();
    assert_eq!(
        sh("sha256sum", &[&origin.dev]),
        before,
        "la copia tocó el origen"
    );
    let v = report.verification.as_ref().unwrap();
    assert_eq!(report.verdict(), Verdict::Reduced, "{:#?}", v.steps);
    let st = v.steps.iter().find(|s| s.name == "estructura").unwrap();
    assert_eq!(st.status, StepStatus::Skipped);
    assert!(st.detail.contains("shutdown /s /t 0"), "{}", st.detail);
    assert_eq!(step(v, "comparacion"), StepStatus::Passed);
}

/// Caso real (EFI de 100 MiB en un Chuwi): un FAT32 con el bit sucio hace
/// que `fsck.vfat -n` salga con 1, pero la copia es idéntica al origen. No
/// es una copia mala: queda en reducida y dice que el original ya estaba así.
#[test]
fn raw_image_of_fat_with_dirty_bit_is_reduced_not_invalid() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let origin = Loop::new(tmp.path(), "origen", 100 << 20);
    sh("mkfs.vfat", &["-I", "-F", "32", &origin.dev]);
    // Bit sucio de FAT32: byte 0x41 del sector de arranque, bit 0.
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(&origin.dev)
            .unwrap();
        f.seek(SeekFrom::Start(0x41)).unwrap();
        f.write_all(&[0x01]).unwrap();
        f.sync_all().unwrap();
    }
    let fsck = Command::new("fsck.vfat")
        .args(["-n", &origin.dev])
        .output()
        .unwrap();
    assert_eq!(fsck.status.code(), Some(1), "el origen debe dar fsck 1");

    let dest = tmp.path().join("copias");
    let (report, _) = backup_raw(
        &mut Session::new(false),
        &RawOptions {
            device: Path::new(&origin.dev),
            dest_dir: &dest,
            scratch_dir: Some(tmp.path()),
            zstd_level: 3,
            hash: HashAlgo::Blake3,
            sign_key: None,
        },
    )
    .unwrap();
    let v = report.verification.as_ref().unwrap();
    let st = v.steps.iter().find(|s| s.name == "estructura").unwrap();
    assert_eq!(st.status, StepStatus::Skipped, "{:#?}", v.steps);
    assert!(
        st.detail.starts_with("el original ya estaba así"),
        "{}",
        st.detail
    );
    assert!(st.detail.contains("Dirty bit is set"), "{}", st.detail);
    // El veredicto entero depende de que este kernel monte FAT.
    let kernel_has_vfat = fs::read_to_string("/proc/filesystems")
        .is_ok_and(|f| f.lines().any(|l| l.trim_end().ends_with("vfat")));
    if kernel_has_vfat {
        assert_eq!(step(v, "montaje"), StepStatus::Passed);
        assert_eq!(report.verdict(), Verdict::Reduced, "{:#?}", v.steps);
    } else {
        eprintln!("este kernel no monta vfat: montaje y veredicto sin comprobar");
    }
    assert_eq!(step(v, "comparacion"), StepStatus::Passed);
    assert_eq!(step(v, "muestra"), StepStatus::Passed);
}

/// Disco entero en un solo archivo: la verificación entra en cada partición
/// (fsck y montaje) y la copia sale válida. La partición sin formato no
/// cuenta.
#[test]
fn raw_image_of_whole_disk_checks_each_partition() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let img = tmp.path().join("disco.img");
    fs::File::create(&img).unwrap().set_len(700 << 20).unwrap();
    let script = "label: gpt\n,64M\n,16M\n,\n";
    let mut child = Command::new("sfdisk")
        .arg("-q")
        .arg(&img)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());

    // Formatea cada partición por su desplazamiento (sin depender de partscan).
    let table: serde_json::Value =
        serde_json::from_str(&sh("sfdisk", &["--json", img.to_str().unwrap()])).unwrap();
    let parts = table["partitiontable"]["partitions"].as_array().unwrap();
    let part_loop = |i: usize| {
        let (start, size) = (
            parts[i]["start"].as_u64().unwrap() * 512,
            parts[i]["size"].as_u64().unwrap() * 512,
        );
        sh(
            "losetup",
            &[
                "--find",
                "--show",
                "--offset",
                &start.to_string(),
                "--sizelimit",
                &size.to_string(),
                img.to_str().unwrap(),
            ],
        )
    };
    let p1 = part_loop(0);
    sh("mkfs.ext4", &["-q", &p1]);
    sh("losetup", &["--detach", &p1]);
    let p3 = part_loop(2);
    sh("mkfs.btrfs", &["-q", &p3]);
    sh("losetup", &["--detach", &p3]);

    let disk = sh("losetup", &["--find", "--show", img.to_str().unwrap()]);
    let dest = tmp.path().join("copias");
    let result = backup_raw(
        &mut Session::new(false),
        &RawOptions {
            device: Path::new(&disk),
            dest_dir: &dest,
            scratch_dir: Some(tmp.path()),
            zstd_level: 3,
            hash: HashAlgo::Blake3,
            sign_key: None,
        },
    );
    sh("losetup", &["--detach", &disk]);
    let (report, _) = result.unwrap();
    let v = report.verification.as_ref().unwrap();
    assert_eq!(report.verdict(), Verdict::Valid, "{:#?}", v.steps);
    let st = v.steps.iter().find(|s| s.name == "estructura").unwrap();
    assert!(st.detail.contains("partición 1"), "{}", st.detail);
    assert!(st.detail.contains("partición 3"), "{}", st.detail);
    assert!(!st.detail.contains("partición 2"), "{}", st.detail);
}

/// Un NTFS limpio se reconoce como tal sin tocarlo, y «no se puede saber»
/// no es «limpio»: sin poder sondear, el estado es desconocido.
#[test]
fn ntfs_probe_is_read_only_and_unknown_is_not_clean() {
    if std::env::var_os("PARTSHIELD_E2E").is_none() {
        eprintln!("omitido: define PARTSHIELD_E2E=1 (necesita root y loop devices)");
        return;
    }
    let have = |p: &str| {
        Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {p}"))
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !have("mkfs.ntfs") || !have("ntfs-3g.probe") {
        eprintln!("omitido: falta ntfs-3g");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let origin = Loop::new(tmp.path(), "origen", 200 << 20);
    sh("mkfs.ntfs", &["-Q", "-q", "-F", &origin.dev]);
    let before = sh("sha256sum", &[&origin.dev]);
    let state = raw::ntfs_state(&mut Session::new(false), Path::new(&origin.dev));
    assert_eq!(state, raw::NtfsState::Clean);
    assert_eq!(
        sh("sha256sum", &[&origin.dev]),
        before,
        "la sonda tocó el origen"
    );

    // Algo que no es NTFS: la sonda no devuelve 0 y el estado es desconocido.
    let other = Loop::new(tmp.path(), "otro", 64 << 20);
    sh("mkfs.ext4", &["-q", &other.dev]);
    let state = raw::ntfs_state(&mut Session::new(false), Path::new(&other.dev));
    assert!(matches!(state, raw::NtfsState::Unknown(_)), "{state:?}");

    // Un dispositivo que no existe: tampoco es «limpio».
    let state = raw::ntfs_state(&mut Session::new(false), &tmp.path().join("no-existe.img"));
    assert!(matches!(state, raw::NtfsState::Unknown(_)), "{state:?}");
}

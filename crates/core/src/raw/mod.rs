//! Modo raw: imagen sector a sector, al estilo de `dd`, comprimida con zstd.
//!
//! Copia todos los bytes del dispositivo, entienda o no su contenido. Es el
//! último recurso cuando ni `btrfs send` ni partclone sirven (features no
//! probadas, sistema de archivos dañado o desconocido). A cambio exige que
//! el origen no esté montado en lectura-escritura, porque una imagen de un
//! sistema de archivos que cambia mientras se lee no es coherente.
//!
//! La verificación es más fuerte que en send: además de restaurar, montar y
//! pasar `btrfs check`, exige que los bytes restaurados den exactamente el
//! mismo hash que los bytes leídos del dispositivo.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::cmd::{guard_path, Cmd, Phase, Session, Ticker};
use crate::detect::blockdev::mounts_below;
use crate::types::{
    Artifact, Digest, HashAlgo, Hasher, RawImage, Step, StepStatus, StreamRef, Verification,
};
use crate::verify::{verdict_of, COMPARACION, ESTRUCTURA, MONTAJE, MUESTRA, RESTAURAR};

/// Tamaño de lectura y de la unidad de escritura dispersa.
const BLOCK: usize = 4 << 20;

pub struct RawBackupOptions<'a> {
    /// Dispositivo (o archivo de imagen) a copiar entero.
    pub device: &'a Path,
    pub dest_dir: &'a Path,
    pub name: &'a str,
    pub zstd_level: i32,
    pub hash: HashAlgo,
}

/// Falla si `device`, o algo que cuelga de él (particiones, LUKS, LVM),
/// está montado en lectura-escritura: la imagen saldría incoherente.
pub fn ensure_not_mounted_rw(s: &mut Session, device: &Path) -> Result<()> {
    if let Some(m) = mounts_below(s, device)?.into_iter().find(|m| m.read_write) {
        bail!(
            "{} está montado en lectura-escritura en {}; desmóntalo o vuelve a montarlo \
             en solo lectura (mount -o remount,ro) antes de la imagen sector a sector",
            m.device,
            m.target
        );
    }
    Ok(())
}

/// Falla si `device` o algo que cuelga de él está montado, aunque sea en
/// solo lectura: escribir debajo de un sistema montado lo corrompe.
pub fn ensure_not_mounted(s: &mut Session, device: &Path) -> Result<()> {
    if let Some(m) = mounts_below(s, device)?.into_iter().next() {
        bail!(
            "{} está montado en {}; desmóntalo antes de restaurar sobre {}",
            m.device,
            m.target,
            device.display()
        );
    }
    Ok(())
}

/// Lee el dispositivo entero y escribe `<name>.raw.zst` en `dest_dir`.
pub fn backup(s: &mut Session, opts: &RawBackupOptions) -> Result<(Artifact, RawImage)> {
    guard_path(opts.device)?;
    ensure_not_mounted_rw(s, opts.device)?;
    std::fs::create_dir_all(opts.dest_dir)?;

    let mut src =
        File::open(opts.device).with_context(|| format!("abriendo {}", opts.device.display()))?;
    let size = src.seek(SeekFrom::End(0))?;
    src.seek(SeekFrom::Start(0))?;

    let stream = opts.dest_dir.join(format!("{}.raw.zst", opts.name));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stream)
        .with_context(|| format!("creando {} (no se sobrescribe)", stream.display()))?;

    s.note(format!(
        "leyendo {} ({size} bytes) y escribiendo {}",
        opts.device.display(),
        stream.display()
    ));
    let mut tick = s.ticker(Phase::Copy, Some(size));
    let result = (|| -> Result<(Digest, Digest, u64)> {
        let tee = Tee::new(BufWriter::new(file), opts.hash);
        let mut enc = zstd::Encoder::new(tee, opts.zstd_level)?;
        enc.multithread(num_threads())?;
        let mut content = Hasher::new(opts.hash);
        let mut buf = vec![0u8; BLOCK];
        let mut done = 0u64;
        while done < size {
            let want = BLOCK.min((size - done) as usize);
            src.read_exact(&mut buf[..want]).with_context(|| {
                format!(
                    "error de lectura en {} cerca del byte {done}; si el disco está fallando, \
                     saca primero una imagen con ddrescue y copia esa imagen",
                    opts.device.display()
                )
            })?;
            content.update(&buf[..want]);
            enc.write_all(&buf[..want])?;
            done += want as u64;
            tick.add(want as u64);
        }
        let mut tee = enc.finish()?;
        tee.flush()?;
        tee.inner.get_ref().sync_all()?;
        Ok((tee.hasher.finalize(), content.finalize(), tee.bytes))
    })();

    match result {
        Ok((digest, content_digest, compressed_bytes)) => Ok((
            Artifact {
                stream,
                snapshot: opts.device.to_path_buf(),
                digest,
                compressed_bytes,
                stream_bytes: size,
                encryption: None,
                chunks: None,
            },
            RawImage {
                device: opts.device.to_path_buf(),
                size_bytes: size,
                content_digest,
            },
        )),
        Err(e) => {
            let _ = std::fs::remove_file(&stream);
            Err(e)
        }
    }
}

/// Restaura una imagen en `target`: un dispositivo de bloque al menos igual
/// de grande, o un archivo nuevo (que se escribe disperso).
///
/// Comprueba el hash del archivo comprimido antes de escribir nada y
/// devuelve el hash de los bytes restaurados, que debe coincidir con
/// `raw.content_digest` (la función falla si no).
pub fn restore_to(
    s: &mut Session,
    stream: &StreamRef,
    raw: &RawImage,
    target: &Path,
) -> Result<Digest> {
    guard_path(target)?;
    guard_path(&stream.path)?;
    if let Some(want) = &stream.digest {
        s.note(format!("comprobando el hash de {}", stream.path.display()));
        let len = std::fs::metadata(&stream.path).map(|m| m.len()).ok();
        let got = Digest::of_file_ticked(
            want.algo,
            &stream.path,
            &mut s.ticker(Phase::CheckFile, len),
        )?;
        if got != *want {
            bail!(
                "{} está dañado: {got}, se esperaba {want}; no se ha escrito nada",
                stream.path.display()
            );
        }
    }

    let is_block = std::fs::metadata(target)
        .map(|m| m.file_type().is_block_device())
        .unwrap_or(false);
    let mut out = if is_block {
        ensure_not_mounted(s, target)?;
        let mut f = OpenOptions::new()
            .write(true)
            .open(target)
            .with_context(|| format!("abriendo {}", target.display()))?;
        let cap = f.seek(SeekFrom::End(0))?;
        if cap < raw.size_bytes {
            bail!(
                "{} tiene {cap} bytes y la imagen {}; el destino debe ser al menos igual de grande",
                target.display(),
                raw.size_bytes
            );
        }
        f.seek(SeekFrom::Start(0))?;
        f
    } else {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .with_context(|| format!("creando {} (no se sobrescribe)", target.display()))?
    };
    s.note(format!(
        "escribiendo {} bytes de {} en {}",
        raw.size_bytes,
        stream.path.display(),
        target.display()
    ));
    let mut tick = s.ticker(Phase::Restore, Some(raw.size_bytes));
    let res = write_restored(&mut out, stream, raw, is_block, &mut tick);
    drop(tick);
    if res.is_err() && !is_block {
        // El archivo lo hemos creado nosotros: a medias no sirve y bloquearía
        // un reintento (no se sobrescribe nunca).
        drop(out);
        let _ = std::fs::remove_file(target);
    }
    res
}

fn write_restored(
    out: &mut File,
    stream: &StreamRef,
    raw: &RawImage,
    is_block: bool,
    tick: &mut Ticker,
) -> Result<Digest> {
    let file =
        File::open(&stream.path).with_context(|| format!("abriendo {}", stream.path.display()))?;
    let mut dec = zstd::Decoder::new(file)?;
    let mut content = Hasher::new(raw.content_digest.algo);
    let mut buf = vec![0u8; BLOCK];
    let mut done = 0u64;
    loop {
        let n = read_full(&mut dec, &mut buf).context("descomprimiendo la imagen")?;
        if n == 0 {
            break;
        }
        content.update(&buf[..n]);
        // En un archivo, los bloques a cero se dejan como huecos; en un
        // dispositivo hay que escribirlos porque puede tener datos viejos.
        if !is_block && buf[..n].iter().all(|&b| b == 0) {
            out.seek(SeekFrom::Current(n as i64))?;
        } else {
            out.write_all(&buf[..n])?;
        }
        done += n as u64;
        tick.add(n as u64);
    }
    if done != raw.size_bytes {
        bail!(
            "la imagen tiene {done} bytes y el informe dice {}; está incompleta",
            raw.size_bytes
        );
    }
    if !is_block {
        out.set_len(done)?;
    }
    out.sync_all()?;

    let got = content.finalize();
    if got != raw.content_digest {
        bail!(
            "los bytes restaurados no son los originales: {got}, se esperaba {}",
            raw.content_digest
        );
    }
    Ok(got)
}

/// Restaura en una imagen temporal y pasa los cinco pasos. Nunca devuelve
/// `Valid` si alguno no pasó.
pub fn verify(
    s: &mut Session,
    stream: &StreamRef,
    raw: &RawImage,
    scratch_dir: &Path,
) -> Result<Verification> {
    std::fs::create_dir_all(scratch_dir)?;
    // Un directorio temporal propio: dos verificaciones a la vez en el mismo
    // directorio no se pisan la imagen.
    let dir = tempfile::Builder::new()
        .prefix("partshield-raw-verify-")
        .tempdir_in(scratch_dir)?;
    let mut scratch = Scratch {
        image: dir.path().join("restaurada.img"),
        _dir: dir,
        loopdev: None,
        mountpoint: tempfile::Builder::new()
            .prefix("partshield-mnt-")
            .tempdir()?,
    };
    let mut steps = Vec::new();
    let mut push = |name, status, detail: String| {
        steps.push(Step {
            name,
            status,
            detail,
        })
    };

    // 1. restaurar (incluye el hash del archivo comprimido) y 4. comparación
    //    (hash de los bytes restaurados contra los del dispositivo).
    let restored = restore_to(s, stream, raw, &scratch.image);
    let (restore_ok, comparison) = match &restored {
        Ok(d) => (
            (
                StepStatus::Passed,
                format!("{} bytes restaurados", raw.size_bytes),
            ),
            (
                StepStatus::Passed,
                format!("idéntica bit a bit al dispositivo: {d}"),
            ),
        ),
        Err(e) => {
            let msg = format!("{e:#}");
            let cmp = if msg.contains("no son los originales") {
                (StepStatus::Failed, msg.clone())
            } else {
                (
                    StepStatus::Failed,
                    "no se ejecutó porque falló la restauración".into(),
                )
            };
            ((StepStatus::Failed, msg), cmp)
        }
    };
    push(RESTAURAR, restore_ok.0, restore_ok.1);

    // 2. estructura y 3. montaje, solo con una imagen completa. Una imagen
    //    de disco entero se comprueba partición a partición.
    if restored.is_ok() {
        match scratch.attach(s) {
            Err(e) => {
                push(ESTRUCTURA, StepStatus::Failed, format!("{e:#}"));
                push(MONTAJE, StepStatus::Failed, format!("{e:#}"));
            }
            Ok(dev) => {
                let mnt = scratch.mountpoint.path().to_path_buf();
                let (structure, mount) = if let Some(why) = no_filesystem_by_design(s, raw, &dev) {
                    (
                        (StepStatus::NotApplicable, why.clone()),
                        (StepStatus::NotApplicable, why),
                    )
                } else if is_partitioned(s, &dev) {
                    check_partitions(s, &scratch.image, &mnt)
                } else {
                    check_filesystem(s, &dev, &mnt)
                };
                push(ESTRUCTURA, structure.0, structure.1);
                push(MONTAJE, mount.0, mount.1);
            }
        }
    } else {
        for name in [ESTRUCTURA, MONTAJE] {
            push(
                name,
                StepStatus::Failed,
                "no se ejecutó porque falló la restauración".into(),
            );
        }
    }

    push(COMPARACION, comparison.0, comparison.1);

    // 5. muestra: relee trozos del dispositivo original y los compara con la
    //    imagen restaurada (detecta un origen que cambió después de la copia).
    if restored.is_err() {
        push(
            "muestra",
            StepStatus::Failed,
            "no se ejecutó porque falló la restauración".into(),
        );
    } else {
        match sample_against_source(raw, &scratch.image) {
            Ok(Some(detail)) => push(MUESTRA, StepStatus::Passed, detail),
            Ok(None) => push(
                "muestra",
                StepStatus::Skipped,
                format!(
                    "{} ya no está disponible para releerlo",
                    raw.device.display()
                ),
            ),
            Err(e) => push(MUESTRA, StepStatus::Failed, format!("{e:#}")),
        }
    }

    scratch.cleanup(s);
    excuse_structure_of_identical_copy(&mut steps);
    let verdict = verdict_of(&steps);
    Ok(Verification {
        verdict,
        steps,
        comparison: None,
    })
}

/// Si la copia es idéntica bit a bit al origen y la muestra releída del
/// origen también coincide, un fallo de «estructura» no es de la copia: el
/// original ya estaba así (un FAT con el bit sucio, por ejemplo). Queda en
/// omitido, con lo que dijo el comprobador, y la copia en «reducida».
fn excuse_structure_of_identical_copy(steps: &mut [Step]) {
    let passed = |steps: &[Step], name: &str| {
        steps
            .iter()
            .any(|s| s.name == name && s.status == StepStatus::Passed)
    };
    if !passed(steps, COMPARACION) || !passed(steps, MUESTRA) {
        return;
    }
    for st in steps.iter_mut() {
        if st.name == ESTRUCTURA && st.status == StepStatus::Failed {
            st.status = StepStatus::Skipped;
            st.detail = format!(
                "el original ya estaba así: la copia es idéntica bit a bit al origen, así que \
                 lo que encontró el comprobador no lo ha puesto la copia. {}",
                st.detail
            );
        }
    }
}

/// Tipos de partición GPT que no llevan sistema de archivos por diseño.
const NO_FS_BY_DESIGN: [(&str, &str); 2] = [
    (
        "e3c9e316-0b5c-4db8-817d-f92df00215ae",
        "reservada de Microsoft (MSR)",
    ),
    (
        "21686148-6449-6e6f-744e-656564454649",
        "de arranque BIOS (GRUB)",
    ),
];

/// Qué partición sin sistema de archivos por diseño es `parttype`, si lo es.
fn no_fs_kind(parttype: &str) -> Option<&'static str> {
    let t = parttype.trim().to_ascii_lowercase();
    NO_FS_BY_DESIGN
        .iter()
        .find(|(guid, _)| *guid == t)
        .map(|(_, kind)| *kind)
}

/// Si el origen es una partición sin sistema de archivos por diseño y la
/// imagen restaurada tampoco tiene ninguno, por qué «estructura» y «montaje»
/// no aplican. Si el origen ya no está para preguntarle el tipo, `None`:
/// los pasos se omiten como siempre.
fn no_filesystem_by_design(s: &mut Session, raw: &RawImage, restored: &str) -> Option<String> {
    if guard_path(&raw.device).is_err() || !raw.device.exists() {
        return None;
    }
    let out = s
        .run_unchecked(
            &Cmd::new("lsblk")
                .arg("-ndo")
                .arg("PARTTYPE")
                .arg(&raw.device),
        )
        .ok()?;
    let kind = no_fs_kind(&out.stdout)?;
    let probe = s
        .run_unchecked(
            &Cmd::new("blkid")
                .arg("-p")
                .arg("-o")
                .arg("export")
                .arg(restored),
        )
        .ok()?;
    let has_content = crate::detect::blockdev::parse_blkid_export(&probe.stdout)
        .1
        .is_some()
        || probe.stdout.lines().any(|l| l.starts_with("PTTYPE="));
    (!has_content).then(|| {
        format!(
            "no aplica: partición {kind}, sin sistema de archivos por diseño; la comparación \
             bit a bit cubre el contenido"
        )
    })
}

const SAMPLES: usize = 64;
const SAMPLE_BYTES: usize = 1 << 20;

/// Compara `SAMPLES` trozos de `SAMPLE_BYTES` en posiciones deterministas
/// (derivadas del hash del contenido). `Ok(None)` si el origen ya no existe.
fn sample_against_source(raw: &RawImage, restored: &Path) -> Result<Option<String>> {
    if guard_path(&raw.device).is_err() || !raw.device.exists() {
        return Ok(None);
    }
    let mut src = File::open(&raw.device)?;
    let mut img = File::open(restored)?;
    let seed = u64::from_str_radix(&raw.content_digest.hex[..16], 16).unwrap_or(1) | 1;
    let offsets = sample_offsets(seed, raw.size_bytes, SAMPLES, SAMPLE_BYTES as u64);
    let (mut a, mut b) = (vec![0u8; SAMPLE_BYTES], vec![0u8; SAMPLE_BYTES]);
    for &off in &offsets {
        let len = SAMPLE_BYTES.min((raw.size_bytes - off) as usize);
        src.seek(SeekFrom::Start(off))?;
        img.seek(SeekFrom::Start(off))?;
        src.read_exact(&mut a[..len])?;
        img.read_exact(&mut b[..len])?;
        if a[..len] != b[..len] {
            bail!(
                "el byte {off} del origen ya no coincide con la copia: el dispositivo ha cambiado \
                 desde la copia o la copia no es fiel"
            );
        }
    }
    Ok(Some(format!(
        "{} trozos de {} KiB releídos del origen e iguales (semilla {seed:#x})",
        offsets.len(),
        SAMPLE_BYTES >> 10
    )))
}

/// Posiciones alineadas y sin repetir; incluye siempre el principio, donde
/// están el superbloque y la tabla de particiones.
fn sample_offsets(mut seed: u64, size: u64, count: usize, chunk: u64) -> Vec<u64> {
    let slots = size.div_ceil(chunk).max(1);
    let mut out = vec![0u64];
    let mut tries = 0;
    while out.len() < count.min(slots as usize) && tries < count * 20 {
        // xorshift64: reproducible y sin dependencias.
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let off = (seed % slots) * chunk;
        if !out.contains(&off) {
            out.push(off);
        }
        tries += 1;
    }
    out.sort_unstable();
    out
}

/// Lee hasta llenar `buf` o llegar al final.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

fn num_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Escritor que cuenta y hashea lo que pasa por él.
struct Tee<W> {
    inner: W,
    hasher: Hasher,
    bytes: u64,
}

impl<W> Tee<W> {
    fn new(inner: W, algo: HashAlgo) -> Self {
        Self {
            inner,
            hasher: Hasher::new(algo),
            bytes: 0,
        }
    }
}

impl<W: Write> Write for Tee<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Comprobador de solo lectura de cada sistema de archivos: programa y
/// argumentos (sin el dispositivo).
fn fs_checker(fstype: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match fstype {
        "ext2" | "ext3" | "ext4" => ("e2fsck", &["-f", "-n"]),
        "vfat" => ("fsck.vfat", &["-n"]),
        "exfat" => ("fsck.exfat", &["-n"]),
        "xfs" => ("xfs_repair", &["-n"]),
        "ntfs" => ("ntfsfix", &["--no-action"]),
        "btrfs" => ("btrfs", &["check", "--readonly"]),
        _ => return None,
    })
}

/// Paso «estructura»: el fsck del sistema de archivos en modo solo lectura. Sin comprobador conocido (o sin el
/// programa instalado) se omite, y la copia queda en «reducida».
fn structure_check(s: &mut Session, dev: &str) -> (StepStatus, String) {
    let fstype = s
        .run_unchecked(&Cmd::new("blkid").arg("-p").arg("-o").arg("export").arg(dev))
        .ok()
        .and_then(|o| crate::detect::blockdev::parse_blkid_export(&o.stdout).1);
    let Some(fstype) = fstype else {
        return (
            StepStatus::Skipped,
            "no tiene un sistema de archivos reconocible; la comparación bit a bit cubre \
             el contenido"
                .into(),
        );
    };
    if fstype == "BitLocker" {
        return (
            StepStatus::Skipped,
            "cifrada con BitLocker: no se puede comprobar por dentro; la comparación bit \
             a bit cubre el contenido. Guarda la clave de recuperación de BitLocker"
                .into(),
        );
    }
    if fstype == "ntfs" {
        match ntfs_state(s, Path::new(dev)) {
            NtfsState::Clean => {}
            NtfsState::NotClean(why) | NtfsState::Unknown(why) => {
                return (StepStatus::Skipped, why)
            }
        }
    }
    // Un ext sin cerrar. Con el diario pendiente, `e2fsck -n` no puede
    // repetirlo y su resultado no dice nada: se omite. Sin diario sí se
    // puede comprobar, pero aunque pase no cuenta como comprobado.
    let mut unclean = None;
    if is_ext(&fstype) {
        if let ExtState::NotClean(why) = ext_state(Path::new(dev)) {
            if ext_journal_pending(Path::new(dev)) {
                return (StepStatus::Skipped, why);
            }
            unclean = Some(why);
        }
    }
    let Some((prog, args)) = fs_checker(&fstype) else {
        return (
            StepStatus::Skipped,
            format!("no hay comprobador de estructura para {fstype}"),
        );
    };
    let mut cmd = Cmd::new(prog);
    for a in args {
        cmd = cmd.arg(a);
    }
    let cmd = cmd.arg(dev);
    let line = format!("{prog} {} {dev}", args.join(" "));
    match s.run_unchecked(&cmd) {
        Ok(o) if o.success => match unclean {
            None => (StepStatus::Passed, format!("{line} sin errores")),
            Some(why) => (
                StepStatus::Skipped,
                format!("{line} no encontró errores, pero {why}"),
            ),
        },
        Ok(o) => {
            let out = if o.stderr.trim().is_empty() {
                &o.stdout
            } else {
                &o.stderr
            };
            (
                StepStatus::Failed,
                format!("{line} encontró problemas: {}", out.trim()),
            )
        }
        Err(e) => (
            StepStatus::Skipped,
            format!("no se pudo ejecutar {prog} ({e:#}); falta en este sistema"),
        ),
    }
}

/// Si un NTFS está cerrado limpiamente. Windows hibernado o apagado con el
/// inicio rápido deja el NTFS a medias: la copia sería fiel, pero de un
/// sistema sin cerrar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NtfsState {
    Clean,
    /// No está cerrado: por qué y cómo arreglarlo.
    NotClean(String),
    /// No se pudo comprobar: por qué. No es lo mismo que limpio.
    Unknown(String),
}

/// Comprueba `dev` con `ntfs-3g.probe`, siempre a través de un loop de
/// solo lectura: el origen no se abre nunca en lectura-escritura, así que
/// la sonda no puede tocarlo (ni repetir su diario). Solo el código 0 es
/// «limpio»; cualquier otro resultado, o que falte la herramienta, es
/// «no se pudo comprobar».
pub fn ntfs_state(s: &mut Session, dev: &Path) -> NtfsState {
    const FIX: &str = "Arranca Windows, apágalo del todo (shutdown /s /t 0) y repite la copia";
    let ro = match s.run(
        Cmd::new("losetup")
            .arg("--find")
            .arg("--show")
            .arg("--read-only")
            .arg(dev),
    ) {
        Ok(l) => l.trim().to_string(),
        Err(e) => {
            return NtfsState::Unknown(format!(
                "no se pudo comprobar si el NTFS está cerrado (loop de solo lectura: {e:#})"
            ))
        }
    };
    let out = s.run_unchecked(&Cmd::new("ntfs-3g.probe").arg("--readwrite").arg(&ro));
    let _ = s.run(Cmd::new("losetup").arg("--detach").arg(&ro));
    match out.map(|o| o.code) {
        Ok(Some(0)) => NtfsState::Clean,
        Ok(Some(14)) => NtfsState::NotClean(format!(
            "Windows está hibernado o se apagó con el inicio rápido: el NTFS no está \
             cerrado. {FIX}"
        )),
        Ok(Some(15)) => NtfsState::NotClean(format!(
            "el NTFS no se cerró limpiamente (diario sin vaciar). {FIX}"
        )),
        Ok(code) => NtfsState::Unknown(format!(
            "no se pudo comprobar si el NTFS está cerrado (ntfs-3g.probe terminó con {}). \
             Por si acaso: {FIX}",
            code.map_or("una señal".to_string(), |c| format!("el código {c}"))
        )),
        Err(e) => NtfsState::Unknown(format!(
            "no se pudo comprobar si el NTFS está cerrado: falta ntfs-3g.probe ({e:#})"
        )),
    }
}

fn is_ext(fstype: &str) -> bool {
    matches!(fstype, "ext2" | "ext3" | "ext4")
}

/// Si un ext2, ext3 o ext4 está cerrado limpiamente. Un Linux hibernado,
/// colgado o apagado a la fuerza deja el diario con cambios sin aplicar:
/// la copia sería fiel, pero de un sistema sin cerrar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtState {
    Clean,
    /// No está cerrado: por qué y cómo arreglarlo.
    NotClean(String),
    /// No se pudo comprobar: por qué. No es lo mismo que limpio.
    Unknown(String),
}

/// Lee el superbloque de `dev` (solo lectura, sin lanzar ningún programa)
/// y mira si se cerró: que el diario no esté pendiente de repetir
/// (`needs_recovery`) y que esté la marca de desmontaje limpio.
pub fn ext_state(dev: &Path) -> ExtState {
    match read_ext_superblock(dev) {
        Ok(sb) => ext_state_of(&sb),
        Err(e) => ExtState::Unknown(format!(
            "no se pudo comprobar si el sistema de archivos ext está cerrado ({e:#})"
        )),
    }
}

fn read_ext_superblock(dev: &Path) -> Result<[u8; EXT_SB_LEN]> {
    guard_path(dev)?;
    let mut f = File::open(dev)?;
    f.seek(SeekFrom::Start(EXT_SB_OFFSET))?;
    let mut sb = [0u8; EXT_SB_LEN];
    f.read_exact(&mut sb)?;
    Ok(sb)
}

/// El diario de `dev` tiene cambios sin aplicar: montarlo en solo lectura
/// exige `noload`, y `e2fsck -n` no puede decir nada fiable.
fn ext_journal_pending(dev: &Path) -> bool {
    read_ext_superblock(dev).is_ok_and(|sb| ext_flags(&sb).is_some_and(|f| f.journal_pending))
}

/// Lo que dice el superbloque ext sobre cómo se cerró.
struct ExtFlags {
    /// `needs_recovery`: el diario tiene cambios sin aplicar.
    journal_pending: bool,
    /// Falta la marca de desmontaje limpio. Sin diario, es la única señal
    /// de un cierre a medias.
    not_unmounted: bool,
}

/// `None` si no es un superbloque ext.
fn ext_flags(sb: &[u8; EXT_SB_LEN]) -> Option<ExtFlags> {
    let u16_at = |o: usize| u16::from_le_bytes([sb[o], sb[o + 1]]);
    let u32_at = |o: usize| u32::from_le_bytes([sb[o], sb[o + 1], sb[o + 2], sb[o + 3]]);
    (u16_at(0x38) == EXT_MAGIC).then(|| ExtFlags {
        journal_pending: u32_at(0x60) & EXT_INCOMPAT_RECOVER != 0,
        not_unmounted: u16_at(0x3A) & EXT_STATE_VALID == 0,
    })
}

const EXT_SB_OFFSET: u64 = 1024;
const EXT_SB_LEN: usize = 1024;
const EXT_MAGIC: u16 = 0xEF53;
/// `s_feature_incompat`: el diario tiene cambios sin aplicar.
const EXT_INCOMPAT_RECOVER: u32 = 0x4;
/// `s_state`: se desmontó limpiamente.
const EXT_STATE_VALID: u16 = 0x1;

/// Estado según los 1024 bytes del superbloque ext (el que empieza en el
/// byte 1024 del dispositivo).
fn ext_state_of(sb: &[u8; EXT_SB_LEN]) -> ExtState {
    const FIX: &str = "Arráncalo, apágalo del todo y repite la copia";
    let Some(flags) = ext_flags(sb) else {
        return ExtState::Unknown(
            "no se pudo comprobar si el sistema de archivos ext está cerrado: no tiene un \
             superbloque ext"
                .into(),
        );
    };
    if flags.journal_pending {
        return ExtState::NotClean(format!(
            "este Linux no se cerró limpiamente (hibernado, colgado o apagado a la fuerza): \
             el diario del sistema de archivos tiene cambios sin aplicar. {FIX}"
        ));
    }
    if flags.not_unmounted {
        return ExtState::NotClean(format!(
            "este sistema de archivos no se desmontó limpiamente (equipo colgado o apagado \
             a la fuerza) y no tiene diario del que recuperarse. {FIX}"
        ));
    }
    ExtState::Clean
}

/// `dev` tiene tabla de particiones y ningún sistema de archivos propio.
fn is_partitioned(s: &mut Session, dev: &str) -> bool {
    let Ok(out) = s.run_unchecked(&Cmd::new("blkid").arg("-p").arg("-o").arg("export").arg(dev))
    else {
        return false;
    };
    let (_, fstype) = crate::detect::blockdev::parse_blkid_export(&out.stdout);
    fstype.is_none() && out.stdout.lines().any(|l| l.starts_with("PTTYPE="))
}

type StepResult = (StepStatus, String);

/// Estructura y montaje (solo lectura, y se desmonta) del sistema de
/// archivos de `dev`.
fn check_filesystem(s: &mut Session, dev: &str, mnt: &Path) -> (StepResult, StepResult) {
    let structure = structure_check(s, dev);
    let mount = match mountable(s, dev) {
        Some(why_not) => (StepStatus::Skipped, why_not),
        None => {
            // Un ext con el diario pendiente no se monta en solo lectura
            // sobre un dispositivo de solo lectura: el kernel querría
            // repetir el diario. `noload` lo monta sin tocarlo.
            let pending = ext_journal_pending(Path::new(dev));
            let (opts, how) = if pending {
                (
                    "ro,noload",
                    "montada en solo lectura sin repetir el diario (noload)",
                )
            } else {
                ("ro", "montada en solo lectura")
            };
            match s.run(Cmd::new("mount").arg("-o").arg(opts).arg(dev).arg(mnt)) {
                Ok(_) => match s.run(Cmd::new("umount").arg(mnt)) {
                    Ok(_) => (StepStatus::Passed, how.into()),
                    Err(e) => (StepStatus::Failed, format!("{e:#}")),
                },
                Err(e) => (StepStatus::Failed, format!("{e:#}")),
            }
        }
    };
    (structure, mount)
}

#[derive(Deserialize)]
struct SfdiskDump {
    partitiontable: SfdiskTable,
}

#[derive(Deserialize)]
struct SfdiskTable {
    #[serde(default = "default_sector")]
    sectorsize: u64,
    #[serde(default)]
    partitions: Vec<SfdiskPart>,
}

#[derive(Deserialize)]
struct SfdiskPart {
    start: u64,
    size: u64,
}

fn default_sector() -> u64 {
    512
}

/// Estructura y montaje de cada partición de una imagen de disco entero.
/// Cada partición se enlaza a su propio loop de solo lectura con
/// `--offset`, sin depender de que el kernel lea la tabla.
///
/// Las particiones sin sistema de archivos (reservadas, sin formato) y la
/// swap no cuentan. Pasa si todas las demás pasan; una que no se puede
/// mirar (cifrada, desconocida, NTFS sin cerrar) lo deja en «omitido».
fn check_partitions(s: &mut Session, image: &Path, mnt: &Path) -> (StepResult, StepResult) {
    let table = s
        .run(Cmd::new("sfdisk").arg("--json").arg(image))
        .and_then(|j| Ok(serde_json::from_str::<SfdiskDump>(&j)?));
    let table = match table {
        Ok(t) => t.partitiontable,
        Err(e) => {
            let why = format!("no se pudo leer la tabla de particiones de la imagen: {e:#}");
            return ((StepStatus::Failed, why.clone()), (StepStatus::Failed, why));
        }
    };
    let (mut structure, mut mount) = (Vec::new(), Vec::new());
    for (i, p) in table.partitions.iter().enumerate() {
        let n = i + 1;
        let dev = s.run(
            Cmd::new("losetup")
                .arg("--find")
                .arg("--show")
                .arg("--read-only")
                .arg("--offset")
                .arg((p.start * table.sectorsize).to_string())
                .arg("--sizelimit")
                .arg((p.size * table.sectorsize).to_string())
                .arg(image),
        );
        let dev = match dev {
            Ok(d) => d.trim().to_string(),
            Err(e) => {
                structure.push((n, StepStatus::Failed, format!("{e:#}")));
                continue;
            }
        };
        let fstype = s
            .run_unchecked(
                &Cmd::new("blkid")
                    .arg("-p")
                    .arg("-o")
                    .arg("export")
                    .arg(&dev),
            )
            .ok()
            .and_then(|o| crate::detect::blockdev::parse_blkid_export(&o.stdout).1);
        if !matches!(fstype.as_deref(), None | Some("swap")) {
            let (st, mo) = check_filesystem(s, &dev, mnt);
            structure.push((n, st.0, st.1));
            mount.push((n, mo.0, mo.1));
        }
        let _ = s.run(Cmd::new("losetup").arg("--detach").arg(&dev));
    }
    (
        merge_partition_results(&structure),
        merge_partition_results(&mount),
    )
}

/// Un fallo manda; si no, una omisión; si no, todo pasó.
fn merge_partition_results(results: &[(usize, StepStatus, String)]) -> StepResult {
    if results.is_empty() {
        return (
            StepStatus::Skipped,
            "ninguna partición tiene un sistema de archivos que comprobar; la comparación \
             bit a bit cubre el contenido"
                .into(),
        );
    }
    let status = if results.iter().any(|r| r.1 == StepStatus::Failed) {
        StepStatus::Failed
    } else if results.iter().any(|r| r.1 == StepStatus::Skipped) {
        StepStatus::Skipped
    } else {
        StepStatus::Passed
    };
    let detail = results
        .iter()
        .map(|(n, st, d)| {
            let mark = match st {
                StepStatus::Passed | StepStatus::NotApplicable => "",
                StepStatus::Skipped => "OMITIDO: ",
                StepStatus::Failed => "FALLÓ: ",
            };
            format!("partición {n}: {mark}{d}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    (status, detail)
}

/// Imagen temporal + loop de solo lectura + montaje, liberados siempre.
/// `None` si `dev` tiene un sistema de archivos que montar; si no, por qué
/// se omite el montaje (un disco entero con tabla de particiones, swap…).
/// Omitirlo deja la copia en «reducida», nunca en «válida».
fn mountable(s: &mut Session, dev: &str) -> Option<String> {
    let out = s
        .run_unchecked(&Cmd::new("blkid").arg("-p").arg("-o").arg("export").arg(dev))
        .ok()?;
    let (_, fstype) = crate::detect::blockdev::parse_blkid_export(&out.stdout);
    let pttype = out
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("PTTYPE="))
        .map(str::to_string);
    match (fstype.as_deref(), pttype) {
        (Some("swap" | "crypto_LUKS" | "LVM2_member" | "linux_raid_member" | "BitLocker"), _) => {
            Some(format!(
                "contiene {}, que no se monta; la comparación bit a bit cubre el contenido",
                fstype.unwrap_or_default()
            ))
        }
        (Some(_), _) => None,
        (None, Some(pt)) => Some(format!(
            "es un disco entero con tabla de particiones {pt}; no se monta cada \
             partición, la comparación bit a bit cubre el contenido"
        )),
        (None, None) => Some(
            "no tiene un sistema de archivos reconocible que montar; la comparación \
             bit a bit cubre el contenido"
                .into(),
        ),
    }
}

struct Scratch {
    image: PathBuf,
    /// Contiene `image`; se borra al soltar `Scratch`, después de la imagen.
    _dir: tempfile::TempDir,
    loopdev: Option<String>,
    mountpoint: tempfile::TempDir,
}

impl Scratch {
    fn attach(&mut self, s: &mut Session) -> Result<String> {
        let dev = s.run(
            Cmd::new("losetup")
                .arg("--find")
                .arg("--show")
                .arg("--read-only")
                .arg(&self.image),
        )?;
        let dev = dev.trim().to_string();
        self.loopdev = Some(dev.clone());
        Ok(dev)
    }

    fn cleanup(&mut self, s: &mut Session) {
        // Por si un montaje de comprobación quedó a medias.
        let _ = s.run_unchecked(
            &Cmd::new("umount")
                .arg("--quiet")
                .arg(self.mountpoint.path()),
        );
        if let Some(dev) = self.loopdev.take() {
            let _ = s.run(Cmd::new("losetup").arg("--detach").arg(dev));
        }
        let _ = std::fs::remove_file(&self.image);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        use std::process::Command;
        let _ = Command::new("umount")
            .arg("--quiet")
            .arg(self.mountpoint.path())
            .status();
        if let Some(dev) = self.loopdev.take() {
            let _ = Command::new("losetup").arg("--detach").arg(dev).status();
        }
        let _ = std::fs::remove_file(&self.image);
    }
}

/// Stream e imagen de un informe en modo raw; `None` si el informe es de
/// otro modo. Si el disco de copias se montó en otra ruta, busca el stream
/// junto al informe.
pub fn load_from_report(path: &Path) -> Result<Option<(StreamRef, RawImage)>> {
    #[derive(Deserialize)]
    struct Partial {
        mode: String,
        raw: Option<RawImage>,
        #[serde(default)]
        chain: Vec<StreamRef>,
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("leyendo {}", path.display()))?;
    let p: Partial = serde_json::from_str(&text)
        .with_context(|| format!("{} no es un informe válido", path.display()))?;
    if p.mode != "raw" {
        return Ok(None);
    }
    let raw = p
        .raw
        .with_context(|| format!("{} no tiene los datos de la imagen", path.display()))?;
    let mut stream = p
        .chain
        .into_iter()
        .next()
        .with_context(|| format!("{} no tiene stream", path.display()))?;
    if !stream.path.exists() {
        if let (Some(dir), Some(name)) = (path.parent(), stream.path.file_name()) {
            stream.path = dir.join(name);
        }
    }
    Ok(Some((stream, raw)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Verdict;

    fn five(structure: StepStatus, comparison: StepStatus, sample: StepStatus) -> Vec<Step> {
        [
            (RESTAURAR, StepStatus::Passed),
            (ESTRUCTURA, structure),
            (MONTAJE, StepStatus::Passed),
            (COMPARACION, comparison),
            (MUESTRA, sample),
        ]
        .into_iter()
        .map(|(name, status)| Step {
            name,
            status,
            detail: "fsck dijo algo".into(),
        })
        .collect()
    }

    #[test]
    fn failed_structure_of_identical_copy_is_reduced_not_invalid() {
        use StepStatus::*;
        let mut steps = five(Failed, Passed, Passed);
        excuse_structure_of_identical_copy(&mut steps);
        assert_eq!(steps[1].status, Skipped);
        assert!(steps[1].detail.starts_with("el original ya estaba así"));
        assert!(steps[1].detail.ends_with("fsck dijo algo"));
        assert_eq!(verdict_of(&steps), Verdict::Reduced);
    }

    #[test]
    fn failed_structure_stays_failed_without_both_comparisons() {
        use StepStatus::*;
        for (cmp, sample) in [(Failed, Passed), (Passed, Failed), (Passed, Skipped)] {
            let mut steps = five(Failed, cmp, sample);
            excuse_structure_of_identical_copy(&mut steps);
            assert_eq!(steps[1].status, Failed, "{cmp:?} {sample:?}");
            assert_eq!(verdict_of(&steps), Verdict::Invalid);
        }
    }

    #[test]
    fn only_msr_and_bios_boot_have_no_filesystem_by_design() {
        assert!(no_fs_kind("E3C9E316-0B5C-4DB8-817D-F92DF00215AE\n").is_some());
        assert!(no_fs_kind("21686148-6449-6e6f-744e-656564454649").is_some());
        // EFI, datos de Windows, Linux, y nada.
        for other in [
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
            "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7",
            "0fc63daf-8483-4772-8e79-3d69d8477de4",
            "",
        ] {
            assert!(no_fs_kind(other).is_none(), "{other}");
        }
    }

    /// Un "dispositivo" de prueba: archivo con datos, ceros y una cola
    /// que no es múltiplo del bloque.
    fn fake_device(dir: &Path) -> PathBuf {
        let path = dir.join("disco.img");
        let mut f = File::create(&path).unwrap();
        let noise: Vec<u8> = (0..3 * BLOCK as u32 + 12_345)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        f.write_all(&noise[..BLOCK]).unwrap();
        f.write_all(&vec![0u8; 2 * BLOCK]).unwrap();
        f.write_all(&noise[BLOCK..]).unwrap();
        path
    }

    fn backup_of(dir: &Path, algo: HashAlgo) -> (Artifact, RawImage) {
        let dev = fake_device(dir);
        backup(
            &mut Session::new(false),
            &RawBackupOptions {
                device: &dev,
                dest_dir: &dir.join("copias"),
                name: "disco",
                zstd_level: 3,
                hash: algo,
            },
        )
        .unwrap()
    }

    #[test]
    fn roundtrip_is_bit_exact_and_sparse() {
        for algo in [HashAlgo::Blake3, HashAlgo::Sha256] {
            let dir = tempfile::tempdir().unwrap();
            let (artifact, raw) = backup_of(dir.path(), algo);
            assert_eq!(
                raw.size_bytes,
                std::fs::metadata(&raw.device).unwrap().len()
            );
            assert_eq!(
                raw.content_digest,
                Digest::of_file(algo, &raw.device).unwrap()
            );

            let target = dir.path().join("restaurado.img");
            let got = restore_to(
                &mut Session::new(false),
                &artifact.stream_ref(),
                &raw,
                &target,
            )
            .unwrap();
            assert_eq!(got, raw.content_digest);
            assert_eq!(
                std::fs::read(&target).unwrap(),
                std::fs::read(&raw.device).unwrap()
            );

            use std::os::unix::fs::MetadataExt;
            let used = std::fs::metadata(&target).unwrap().blocks() * 512;
            assert!(
                used < raw.size_bytes - BLOCK as u64,
                "los ceros deben quedar como huecos"
            );
        }
    }

    #[test]
    fn backup_and_restore_count_every_byte() {
        use crate::cmd::Progress;
        let dir = tempfile::tempdir().unwrap();
        let dev = fake_device(dir.path());
        let size = std::fs::metadata(&dev).unwrap().len();
        let (tx, rx) = std::sync::mpsc::channel();
        let (notes_tx, notes) = std::sync::mpsc::channel();
        let mut s = Session::new(false);
        s.bytes = Some(crate::cmd::ProgressSink::channel(tx));
        s.progress = Some(notes_tx);
        let (artifact, raw) = backup(
            &mut s,
            &RawBackupOptions {
                device: &dev,
                dest_dir: &dir.path().join("copias"),
                name: "disco",
                zstd_level: 3,
                hash: HashAlgo::Blake3,
            },
        )
        .unwrap();
        let copy: Vec<Progress> = rx.try_iter().collect();
        assert!(copy
            .iter()
            .all(|p| p.phase == Phase::Copy && p.total == Some(size)));
        assert_eq!(copy.first().unwrap().done, 0);
        assert_eq!(copy.last().unwrap().done, size);
        assert!(copy.windows(2).all(|w| w[0].done <= w[1].done));

        restore_to(
            &mut s,
            &artifact.stream_ref(),
            &raw,
            &dir.path().join("restaurado.img"),
        )
        .unwrap();
        let back: Vec<Progress> = rx.try_iter().collect();
        let last = |phase| *back.iter().rfind(|p| p.phase == phase).unwrap();
        let file = artifact.compressed_bytes;
        assert_eq!(
            last(Phase::CheckFile),
            Progress {
                phase: Phase::CheckFile,
                done: file,
                total: Some(file),
                step: None
            }
        );
        assert_eq!(
            last(Phase::Restore),
            Progress {
                phase: Phase::Restore,
                done: size,
                total: Some(size),
                step: None
            }
        );
        // Lo que se hace sin lanzar ningún programa también se anuncia.
        let notes: Vec<String> = notes.try_iter().collect();
        for word in ["# leyendo", "# comprobando el hash", "# escribiendo"] {
            assert!(
                notes.iter().any(|n| n.starts_with(word)),
                "{word}: {notes:?}"
            );
        }
    }

    #[test]
    fn damaged_stream_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (artifact, raw) = backup_of(dir.path(), HashAlgo::Blake3);
        let mut bytes = std::fs::read(&artifact.stream).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&artifact.stream, bytes).unwrap();
        let target = dir.path().join("restaurado.img");
        let err = restore_to(
            &mut Session::new(false),
            &artifact.stream_ref(),
            &raw,
            &target,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("dañado"));
        assert!(!target.exists());
    }

    #[test]
    fn wrong_content_digest_is_caught_even_without_stream_hash() {
        let dir = tempfile::tempdir().unwrap();
        let (artifact, mut raw) = backup_of(dir.path(), HashAlgo::Blake3);
        raw.content_digest.hex = "00".repeat(32);
        let err = restore_to(
            &mut Session::new(false),
            &StreamRef::plain(artifact.stream.clone()),
            &raw,
            &dir.path().join("r.img"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no son los originales"));
    }

    #[test]
    fn never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let (artifact, raw) = backup_of(dir.path(), HashAlgo::Blake3);
        let target = dir.path().join("ocupado.img");
        std::fs::write(&target, "mío").unwrap();
        assert!(restore_to(
            &mut Session::new(false),
            &artifact.stream_ref(),
            &raw,
            &target
        )
        .is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"m\xc3\xado");
    }

    /// Superbloque ext mínimo: magia, `s_feature_incompat` y la marca de
    /// desmontaje limpio.
    fn ext_sb(incompat: u32) -> [u8; EXT_SB_LEN] {
        let mut sb = [0u8; EXT_SB_LEN];
        sb[0x38..0x3A].copy_from_slice(&EXT_MAGIC.to_le_bytes());
        sb[0x3A..0x3C].copy_from_slice(&EXT_STATE_VALID.to_le_bytes());
        sb[0x60..0x64].copy_from_slice(&incompat.to_le_bytes());
        sb
    }

    #[test]
    fn ext_without_the_clean_unmount_mark_is_not_clean() {
        // Sin diario (ext2, o ext4 sin él) un cierre a medias solo deja
        // esta señal: falta la marca, y `needs_recovery` no está.
        let mut sb = ext_sb(0x2);
        sb[0x3A..0x3C].copy_from_slice(&0u16.to_le_bytes());
        let state = ext_state_of(&sb);
        assert!(
            matches!(&state, ExtState::NotClean(why) if why.contains("no se desmontó")),
            "{state:?}"
        );
        let flags = ext_flags(&sb).unwrap();
        assert!(flags.not_unmounted && !flags.journal_pending);
        // Con la marca de error además de la de limpio sigue siendo cosa
        // de e2fsck, no de este aviso.
        let mut errors = ext_sb(0x2);
        errors[0x3A..0x3C].copy_from_slice(&(EXT_STATE_VALID | 0x2).to_le_bytes());
        assert_eq!(ext_state_of(&errors), ExtState::Clean);
    }

    #[test]
    fn ext_with_pending_journal_is_not_clean() {
        // 0x2 filetype, 0x40 extents: lo normal en un ext4 cerrado.
        assert_eq!(ext_state_of(&ext_sb(0x2 | 0x40)), ExtState::Clean);
        let pending = ext_state_of(&ext_sb(0x2 | 0x40 | EXT_INCOMPAT_RECOVER));
        assert!(
            matches!(&pending, ExtState::NotClean(why) if why.contains("diario")),
            "{pending:?}"
        );
        assert!(matches!(
            ext_state_of(&[0u8; EXT_SB_LEN]),
            ExtState::Unknown(_)
        ));
    }

    #[test]
    fn ext_state_of_a_file_that_is_not_ext_is_unknown_not_clean() {
        let dir = tempfile::tempdir().unwrap();
        let short = dir.path().join("corto.img");
        std::fs::write(&short, [0u8; 100]).unwrap();
        assert!(matches!(ext_state(&short), ExtState::Unknown(_)));
        assert!(matches!(
            ext_state(&dir.path().join("no-existe")),
            ExtState::Unknown(_)
        ));
    }

    #[test]
    fn sample_offsets_are_deterministic_aligned_and_cover_start() {
        let a = sample_offsets(42, 100 << 20, 64, 1 << 20);
        assert_eq!(a, sample_offsets(42, 100 << 20, 64, 1 << 20));
        assert_eq!(a[0], 0);
        assert!(a.iter().all(|o| o % (1 << 20) == 0 && *o < 100 << 20));
        assert_eq!(sample_offsets(7, 3 << 20, 64, 1 << 20).len(), 3);
    }
}

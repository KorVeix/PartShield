//! Runs external tools and keeps a record of every command executed.
//!
//! The GUI shows these records verbatim, so a user can always see exactly
//! what ran and repeat it by hand.

use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct Cmd {
    program: OsString,
    args: Vec<OsString>,
}

impl Cmd {
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    pub fn arg(mut self, a: impl Into<OsString>) -> Self {
        self.args.push(a.into());
        self
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.args);
        c
    }
}

/// With `PARTSHIELD_SANDBOX=1`, every command is refused if it names a
/// device other than a loop device. Tests and agents always run with it.
pub fn sandboxed() -> bool {
    std::env::var_os("PARTSHIELD_SANDBOX").is_some_and(|v| v == "1")
}

fn is_real_device(a: &str) -> bool {
    if !a.starts_with("/dev/")
        || a.starts_with("/dev/loop")
        || matches!(a, "/dev/null" | "/dev/zero" | "/dev/urandom")
    {
        return false;
    }
    // Dispositivos dm (LUKS, LVM) solo si todo lo que tienen debajo son loops.
    let dm = a
        .strip_prefix("/dev/mapper/partshield-test-")
        .and(std::fs::canonicalize(a).ok())
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| {
            a.strip_prefix("/dev/")
                .filter(|n| n.starts_with("dm-"))
                .map(str::to_string)
        });
    match dm {
        Some(name) => !dm_on_loops(&name),
        None => true,
    }
}

/// Cada esclavo del dispositivo dm, recursivamente, es un loop device.
fn dm_on_loops(name: &str) -> bool {
    let Ok(rd) = std::fs::read_dir(format!("/sys/class/block/{name}/slaves")) else {
        return false;
    };
    let slaves: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    !slaves.is_empty()
        && slaves
            .iter()
            .all(|s| s.starts_with("loop") || (s.starts_with("dm-") && dm_on_loops(s)))
}

/// Guard for code that opens a path directly instead of through `Cmd`.
/// Resolves symlinks (e.g. `/dev/disk/by-uuid/…`) before deciding.
pub fn guard_path(path: &std::path::Path) -> Result<()> {
    if !sandboxed() {
        return Ok(());
    }
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    for p in [path, resolved.as_path()] {
        if is_real_device(&p.to_string_lossy()) {
            bail!(
                "PARTSHIELD_SANDBOX: acceso directo a {} denegado; en pruebas solo /dev/loop*",
                p.display()
            );
        }
    }
    Ok(())
}

impl Cmd {
    /// First argument that is a `/dev/` path other than a loop device,
    /// also through symlinks (`/tmp/disco -> /dev/sda`).
    fn real_device(&self) -> Option<String> {
        std::iter::once(&self.program)
            .chain(&self.args)
            .map(|a| a.to_string_lossy())
            .flat_map(|a| {
                // Also catch `if=/dev/sda` style arguments.
                a.split('=').map(str::to_string).collect::<Vec<_>>()
            })
            .find_map(|a| {
                if is_real_device(&a) {
                    return Some(a);
                }
                let resolved = std::fs::canonicalize(&a).ok()?;
                let resolved = resolved.to_string_lossy();
                is_real_device(&resolved).then(|| format!("{a} ({resolved})"))
            })
    }
}

impl fmt::Display for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", quote(&self.program))?;
        for a in &self.args {
            write!(f, " {}", quote(a))?;
        }
        Ok(())
    }
}

fn quote(s: &OsString) -> String {
    let s = s.to_string_lossy();
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        s.into_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Cómo empieza una línea de `Session::progress` que no es un comando.
pub const NOTE_PREFIX: &str = "# ";

#[derive(Debug, Clone, Serialize)]
pub struct CommandRecord {
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u128,
}

/// Qué se está haciendo mientras avanzan los bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Leer el origen y escribir la copia.
    Copy,
    /// Releer un archivo de la copia para comprobar su hash.
    CheckFile,
    /// Escribir la copia: en el temporal de comprobación o en su sitio.
    Restore,
    /// Comparar el contenido restaurado con el original.
    Compare,
}

/// Avance por bytes de una operación larga. `total` falta cuando no se
/// puede saber de antemano (el tamaño de un `btrfs send`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    pub done: u64,
    pub total: Option<u64>,
    /// En una serie de operaciones de la misma fase cuyo total conjunto no
    /// se sabe de antemano (comparar cada subvolumen): cuál es esta, desde
    /// 0, y cuántas son. `done` y `total` son entonces los de esta sola.
    pub step: Option<(u32, u32)>,
}

/// Quién recibe el avance por bytes. Se llama desde el hilo que hace el
/// trabajo, en orden: quien lo use para mandar eventos por un canal los
/// verá en el mismo orden que los demás eventos de ese hilo.
#[derive(Clone)]
pub struct ProgressSink(Arc<dyn Fn(Progress) + Send + Sync>);

impl ProgressSink {
    pub fn new(f: impl Fn(Progress) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Manda cada avance por `tx`. Un receptor cerrado no detiene nada.
    pub fn channel(tx: Sender<Progress>) -> Self {
        Self::new(move |p| {
            let _ = tx.send(p);
        })
    }
}

impl fmt::Debug for ProgressSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProgressSink")
    }
}

/// Varias operaciones seguidas de la misma fase contadas como una sola:
/// los contadores que se abran mientras dure suman aquí.
#[derive(Debug)]
struct Span {
    phase: Phase,
    total: Option<u64>,
    done: Arc<AtomicU64>,
    /// Si es una serie: la siguiente operación y cuántas son.
    steps: Option<(Arc<AtomicU32>, u32)>,
}

/// Cuenta los bytes de una operación y los manda a quien escuche, como
/// mucho unas diez veces por segundo. Sin nadie escuchando no hace nada.
pub struct Ticker {
    tx: Option<ProgressSink>,
    phase: Phase,
    total: Option<u64>,
    step: Option<(u32, u32)>,
    /// Bytes de esta operación.
    own: u64,
    /// Con un tramo abierto, el contador común.
    shared: Option<Arc<AtomicU64>>,
    last: Option<Instant>,
}

/// Cada cuánto se manda el avance.
const TICK: std::time::Duration = std::time::Duration::from_millis(100);

impl Ticker {
    /// Un contador que no avisa a nadie.
    pub fn off() -> Self {
        Self {
            tx: None,
            phase: Phase::Copy,
            total: None,
            step: None,
            own: 0,
            shared: None,
            last: None,
        }
    }

    pub fn add(&mut self, bytes: u64) {
        self.own += bytes;
        if let Some(shared) = &self.shared {
            shared.fetch_add(bytes, Ordering::Relaxed);
        }
        if self.last.map_or(true, |t| t.elapsed() >= TICK) {
            self.send();
        }
    }

    fn send(&mut self) {
        let Some(tx) = &self.tx else { return };
        let done = match &self.shared {
            Some(shared) => shared.load(Ordering::Relaxed),
            None => self.own,
        };
        (tx.0)(Progress {
            phase: self.phase,
            done,
            total: self.total,
            step: self.step,
        });
        self.last = Some(Instant::now());
    }
}

impl Drop for Ticker {
    /// El último valor se manda siempre, aunque la operación falle.
    fn drop(&mut self) {
        self.send();
    }
}

/// Lector que cuenta lo que pasa por él.
pub struct TickReader<'a, R> {
    pub inner: R,
    pub tick: &'a mut Ticker,
}

impl<R: Read> Read for TickReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.tick.add(n as u64);
        Ok(n)
    }
}

#[derive(Debug, Default)]
pub struct Session {
    pub records: Vec<CommandRecord>,
    /// Print each command to stderr before running it.
    pub echo: bool,
    /// Si está, recibe cada comando antes de lanzarlo (la interfaz lo
    /// muestra en vivo). Un receptor cerrado no detiene nada.
    pub progress: Option<std::sync::mpsc::Sender<String>>,
    /// Si está, recibe el avance por bytes de las operaciones largas.
    pub bytes: Option<ProgressSink>,
    spans: Vec<Span>,
}

impl Session {
    pub fn new(echo: bool) -> Self {
        Self {
            records: Vec::new(),
            echo,
            progress: None,
            bytes: None,
            spans: Vec::new(),
        }
    }

    /// Contador de bytes de una operación de `phase`. Dentro de un tramo
    /// abierto de esa fase suma al total del tramo y `total` no cuenta.
    pub fn ticker(&self, phase: Phase, total: Option<u64>) -> Ticker {
        let span = self.spans.iter().rev().find(|sp| sp.phase == phase);
        // En una serie cada operación cuenta lo suyo y dice cuál es; en un
        // tramo normal todas suman al mismo total.
        let step = span
            .and_then(|sp| sp.steps.as_ref())
            .map(|(next, n)| (next.fetch_add(1, Ordering::Relaxed).min(n - 1), *n));
        let joined = span.filter(|sp| sp.steps.is_none());
        let mut t = Ticker {
            tx: self.bytes.clone(),
            phase,
            total: joined.map_or(total, |sp| sp.total),
            step,
            own: 0,
            shared: joined.map(|sp| sp.done.clone()),
            last: None,
        };
        t.send();
        t
    }

    /// Abre un tramo: hasta `close_span`, las operaciones de `phase`
    /// cuentan como una sola de `total` bytes.
    pub fn open_span(&mut self, phase: Phase, total: Option<u64>) {
        self.spans.push(Span {
            phase,
            total,
            done: Arc::new(AtomicU64::new(0)),
            steps: None,
        });
    }

    /// Abre una serie: hasta `close_span`, cada operación de `phase` es una
    /// de `count`, con su propio total. Para cuando el total conjunto no se
    /// sabe hasta ir haciendo cada una.
    pub fn open_steps(&mut self, phase: Phase, count: u32) {
        self.spans.push(Span {
            phase,
            total: None,
            done: Arc::new(AtomicU64::new(0)),
            steps: Some((Arc::new(AtomicU32::new(0)), count.max(1))),
        });
    }

    pub fn close_span(&mut self, phase: Phase) {
        if let Some(i) = self.spans.iter().rposition(|sp| sp.phase == phase) {
            self.spans.remove(i);
        }
    }

    /// Algo que se hace sin lanzar ningún programa (leer un disco, calcular
    /// un hash): la interfaz lo enseña entre los comandos, con `#` delante.
    /// No queda en el informe, que solo guarda comandos.
    pub fn note(&self, text: impl AsRef<str>) {
        if self.echo {
            eprintln!("# {}", text.as_ref());
        }
        if let Some(tx) = &self.progress {
            let _ = tx.send(format!("{NOTE_PREFIX}{}", text.as_ref()));
        }
    }

    fn announce(&self, cmd: &Cmd) -> Result<()> {
        if sandboxed() {
            if let Some(dev) = cmd.real_device() {
                bail!("PARTSHIELD_SANDBOX: `{cmd}` toca {dev}; en pruebas solo se permiten /dev/loop*");
            }
        }
        if self.echo {
            eprintln!("$ {cmd}");
        }
        if let Some(tx) = &self.progress {
            let _ = tx.send(cmd.to_string());
        }
        Ok(())
    }

    fn record(&mut self, cmd: &Cmd, code: Option<i32>, start: Instant) {
        self.records.push(CommandRecord {
            command: cmd.to_string(),
            exit_code: code,
            duration_ms: start.elapsed().as_millis(),
        });
    }

    /// Runs a command to completion and returns its stdout. Fails on a
    /// non-zero exit, including stderr in the error.
    pub fn run(&mut self, cmd: Cmd) -> Result<String> {
        let out = self.run_unchecked(&cmd)?;
        if !out.success {
            bail!(
                "`{cmd}` falló ({}): {}",
                exit_reason(out.code, out.signal),
                out.stderr.trim()
            );
        }
        Ok(out.stdout)
    }

    pub fn run_unchecked(&mut self, cmd: &Cmd) -> Result<Output> {
        self.announce(cmd)?;
        let start = Instant::now();
        let out = cmd
            .command()
            .stdin(Stdio::null())
            .output()
            .map_err(|e| spawn_error(&cmd.to_string(), e))?;
        self.record(cmd, out.status.code(), start);
        Ok(Output {
            success: out.status.success(),
            code: out.status.code(),
            signal: std::os::unix::process::ExitStatusExt::signal(&out.status),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// Runs `cmd` with its stdout handed to `consume`.
    pub fn pipe_out<T>(
        &mut self,
        cmd: Cmd,
        consume: impl FnOnce(&mut dyn Read) -> Result<T>,
    ) -> Result<T> {
        self.announce(&cmd)?;
        let start = Instant::now();
        let mut child = spawn(&cmd, Stdio::null(), Stdio::piped())?;
        let stderr = drain_stderr(&mut child);
        let mut stdout = child.stdout.take().expect("piped stdout");
        let res = consume(&mut stdout);
        drop(stdout);
        let res = self.finish(&cmd, child, stderr, start, res)?;
        Ok(res)
    }

    /// Runs `cmd` with `produce` writing its stdin.
    pub fn pipe_in(
        &mut self,
        cmd: Cmd,
        produce: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<()> {
        self.announce(&cmd)?;
        let start = Instant::now();
        let mut child = spawn(&cmd, Stdio::piped(), Stdio::null())?;
        let stderr = drain_stderr(&mut child);
        let mut stdin = child.stdin.take().expect("piped stdin");
        let res = produce(&mut stdin);
        drop(stdin);
        self.finish(&cmd, child, stderr, start, res)
    }

    fn finish<T>(
        &mut self,
        cmd: &Cmd,
        mut child: Child,
        stderr: std::thread::JoinHandle<Vec<u8>>,
        start: Instant,
        res: Result<T>,
    ) -> Result<T> {
        let status = child
            .wait()
            .with_context(|| format!("esperando a `{cmd}`"))?;
        let stderr = stderr.join().unwrap_or_default();
        self.record(cmd, status.code(), start);
        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr);
            bail!(
                "`{cmd}` falló ({}): {}",
                exit_reason(
                    status.code(),
                    std::os::unix::process::ExitStatusExt::signal(&status)
                ),
                stderr.trim()
            );
        }
        res.with_context(|| format!("procesando la salida de `{cmd}`"))
    }
}

/// Lee stderr en otro hilo mientras el hilo principal escribe stdin o lee
/// stdout: si el hijo llenara la tubería de stderr sin que nadie la
/// vaciara, se quedaría bloqueado y nosotros esperándolo.
fn drain_stderr(child: &mut Child) -> std::thread::JoinHandle<Vec<u8>> {
    let mut err = child.stderr.take().expect("piped stderr");
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err.read_to_end(&mut buf);
        buf
    })
}

fn spawn(cmd: &Cmd, stdin: Stdio, stdout: Stdio) -> Result<Child> {
    cmd.command()
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(&cmd.to_string(), e))
}

/// Aviso cuando lo que falla no es el comando sino poder leerlo: el
/// sistema de PartShield vive en el USB de arranque.
const UNREADABLE_SYSTEM: &str = "el sistema de PartShield no se puede leer: el USB de arranque \
    falla o se ha soltado, o un disco USB ha tumbado el bus. Reinicia desde el USB y, si \
    se repite, cambia de puerto o de disco";

/// Por qué terminó mal un comando: su código de salida o la señal que lo
/// mató. Un programa que muere por una señal al lanzarse suele ser que no
/// se pudo leer del disco.
pub fn exit_reason(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(c), _) => format!("código Some({c})"),
        (None, Some(sig)) => format!("lo mató la señal {sig}; {UNREADABLE_SYSTEM}"),
        (None, None) => "terminó sin código de salida".into(),
    }
}

/// Error al lanzar un comando; con un error de entrada/salida, explica que
/// el propio sistema no se puede leer.
fn spawn_error(cmd: &str, e: std::io::Error) -> anyhow::Error {
    const EIO: i32 = 5;
    if e.raw_os_error() == Some(EIO) {
        anyhow::anyhow!("no se pudo ejecutar `{cmd}`: {e}. Parece que {UNREADABLE_SYSTEM}")
    } else {
        anyhow::Error::new(e).context(format!("no se pudo ejecutar `{cmd}`"))
    }
}

#[derive(Debug)]
pub struct Output {
    pub success: bool,
    pub code: Option<i32>,
    /// Señal que mató al proceso, si no terminó por sí mismo.
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_that_mean_the_system_is_unreadable_say_so() {
        assert_eq!(exit_reason(Some(1), None), "código Some(1)");
        let killed = exit_reason(None, Some(7));
        assert!(
            killed.contains("señal 7") && killed.contains("USB de arranque"),
            "{killed}"
        );
        let eio = spawn_error(
            "btrfs subvolume list /x",
            std::io::Error::from_raw_os_error(5),
        );
        assert!(format!("{eio:#}").contains("no se puede leer"), "{eio:#}");
        let missing = spawn_error("nada", std::io::Error::from_raw_os_error(2));
        assert!(!format!("{missing:#}").contains("USB"), "{missing:#}");
    }

    #[test]
    fn sandbox_spots_real_devices_only() {
        let real = |c: Cmd| c.real_device();
        assert_eq!(
            real(Cmd::new("btrfs").arg("check").arg("/dev/nvme0n1p2")),
            Some("/dev/nvme0n1p2".into())
        );
        assert_eq!(
            real(Cmd::new("dd").arg("if=/dev/sda").arg("of=x")),
            Some("/dev/sda".into())
        );
        assert_eq!(real(Cmd::new("mount").arg("/dev/loop3").arg("/mnt")), None);
        assert_eq!(real(Cmd::new("dd").arg("if=/dev/zero")), None);
        // Un dm que no existe (o no cuelga de loops) se trata como real.
        assert_eq!(
            real(Cmd::new("mount").arg("/dev/dm-999")),
            Some("/dev/dm-999".into())
        );
        assert_eq!(
            real(Cmd::new("mount").arg("/dev/mapper/partshield-test-nada")),
            Some("/dev/mapper/partshield-test-nada".into())
        );
        assert_eq!(
            real(Cmd::new("mount").arg("/dev/mapper/cryptroot")),
            Some("/dev/mapper/cryptroot".into())
        );
    }

    #[test]
    fn sandbox_follows_symlinks_to_devices() {
        // /dev/full existe en cualquier Linux y no es un loop.
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("disco");
        std::os::unix::fs::symlink("/dev/full", &link).unwrap();
        let l = link.display().to_string();
        let found = Cmd::new("btrfs").arg("check").arg(&link).real_device();
        assert_eq!(found, Some(format!("{l} (/dev/full)")));
        let found = Cmd::new("dd").arg(format!("of={l}")).real_device();
        assert_eq!(found, Some(format!("{l} (/dev/full)")));
        let to_loop = dir.path().join("bucle");
        std::os::unix::fs::symlink("/dev/loop0", &to_loop).unwrap();
        assert_eq!(Cmd::new("mount").arg(&to_loop).real_device(), None);
    }

    #[test]
    fn pipes_survive_a_flood_on_stderr() {
        // 1 MiB a stderr mientras se escribe stdin: sin vaciar stderr en
        // paralelo, el hijo se bloquearía y esto no terminaría nunca.
        let mut s = Session::new(false);
        let res = s.pipe_in(
            Cmd::new("sh")
                .arg("-c")
                .arg("head -c 1048576 /dev/zero >&2; cat >/dev/null; exit 3"),
            |w| {
                w.write_all(&[1u8; 1 << 20])?;
                Ok(())
            },
        );
        let err = format!("{:#}", res.unwrap_err());
        assert!(
            err.contains("código Some(3)"),
            "{}",
            &err[..80.min(err.len())]
        );
        let got = s
            .pipe_out(
                Cmd::new("sh")
                    .arg("-c")
                    .arg("head -c 1048576 /dev/zero >&2; echo fin"),
                |r| {
                    let mut out = String::new();
                    r.read_to_string(&mut out)?;
                    Ok(out)
                },
            )
            .unwrap();
        assert_eq!(got, "fin\n");
    }

    #[test]
    fn ticker_reports_first_and_last_value_and_spans_add_up() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut s = Session::new(false);
        s.bytes = Some(ProgressSink::channel(tx));
        {
            let mut t = s.ticker(Phase::Copy, Some(10));
            t.add(4);
            t.add(6);
        }
        let got: Vec<Progress> = rx.try_iter().collect();
        assert_eq!(got.first().unwrap().done, 0);
        assert_eq!(
            *got.last().unwrap(),
            Progress {
                phase: Phase::Copy,
                done: 10,
                total: Some(10),
                step: None
            }
        );
        assert!(got.windows(2).all(|w| w[0].done <= w[1].done));

        // Dos archivos de 5 y 7 bytes dentro de un tramo de 12: el segundo
        // sigue donde acabó el primero, y la otra fase no se mezcla.
        s.open_span(Phase::CheckFile, Some(12));
        s.ticker(Phase::CheckFile, Some(5)).add(5);
        s.ticker(Phase::Restore, Some(3)).add(3);
        s.ticker(Phase::CheckFile, Some(7)).add(7);
        s.close_span(Phase::CheckFile);
        s.ticker(Phase::CheckFile, Some(2)).add(2);
        let got: Vec<Progress> = rx.try_iter().collect();
        let check: Vec<(u64, Option<u64>)> = got
            .iter()
            .filter(|p| p.phase == Phase::CheckFile)
            .map(|p| (p.done, p.total))
            .collect();
        assert!(check.contains(&(5, Some(12))), "{check:?}");
        assert!(check.contains(&(12, Some(12))), "{check:?}");
        assert_eq!(*check.last().unwrap(), (2, Some(2)));
        assert!(got.contains(&Progress {
            phase: Phase::Restore,
            done: 3,
            total: Some(3),
            step: None
        }));
    }

    #[test]
    fn a_series_numbers_each_operation_and_keeps_its_own_total() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut s = Session::new(false);
        s.bytes = Some(ProgressSink::channel(tx));
        s.open_steps(Phase::Compare, 2);
        s.ticker(Phase::Compare, Some(5)).add(5);
        s.ticker(Phase::Compare, Some(9)).add(9);
        // Una de más no se sale de la serie.
        s.ticker(Phase::Compare, Some(1)).add(1);
        s.close_span(Phase::Compare);
        s.ticker(Phase::Compare, Some(4)).add(4);
        let last: Vec<Progress> = rx.try_iter().filter(|p| Some(p.done) == p.total).collect();
        let seen: Vec<_> = last.iter().map(|p| (p.done, p.step)).collect();
        assert_eq!(
            seen,
            [
                (5, Some((0, 2))),
                (9, Some((1, 2))),
                (1, Some((1, 2))),
                (4, None)
            ]
        );
    }

    #[test]
    fn a_sink_is_called_in_order_on_the_working_thread() {
        // Avance y cambios de paso por el mismo canal: llegan en el orden
        // en que ocurrieron, sin hilos intermedios que los crucen.
        #[derive(Debug, PartialEq)]
        enum Ev {
            Step(u32),
            Bytes(u64),
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let mut s = Session::new(false);
        let bytes_tx = tx.clone();
        s.bytes = Some(ProgressSink::new(move |p| {
            let _ = bytes_tx.send(Ev::Bytes(p.done));
        }));
        for step in 0..3 {
            tx.send(Ev::Step(step)).unwrap();
            s.ticker(Phase::Restore, Some(7)).add(7);
        }
        let got: Vec<Ev> = rx.try_iter().collect();
        let steps: Vec<usize> = got
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, Ev::Step(_)))
            .map(|(i, _)| i)
            .collect();
        // Entre un paso y el siguiente están todos los bytes del primero,
        // acabando en 7.
        for w in steps.windows(2) {
            assert_eq!(got[w[1] - 1], Ev::Bytes(7), "{got:?}");
        }
        assert_eq!(*got.last().unwrap(), Ev::Bytes(7));
    }

    #[test]
    fn notes_reach_the_listener_marked_and_are_not_recorded() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut s = Session::new(false);
        s.progress = Some(tx);
        s.note("comprobando el hash de x.zst");
        s.run(Cmd::new("true")).unwrap();
        let got: Vec<String> = rx.try_iter().collect();
        assert_eq!(got, ["# comprobando el hash de x.zst", "true"]);
        assert_eq!(s.records.len(), 1);
    }

    #[test]
    fn display_quotes_only_when_needed() {
        let c = Cmd::new("btrfs")
            .arg("send")
            .arg("/mnt/mis datos")
            .arg("it's");
        assert_eq!(c.to_string(), r"btrfs send '/mnt/mis datos' 'it'\''s'");
    }

    #[test]
    fn records_commands_and_failures() {
        let mut s = Session::new(false);
        assert_eq!(s.run(Cmd::new("echo").arg("hola")).unwrap(), "hola\n");
        assert!(s.run(Cmd::new("false")).is_err());
        assert_eq!(s.records.len(), 2);
        assert_eq!(s.records[0].exit_code, Some(0));
        assert_eq!(s.records[1].exit_code, Some(1));
    }

    #[test]
    fn pipes_both_ways() {
        let mut s = Session::new(false);
        let got = s
            .pipe_out(Cmd::new("printf").arg("abc"), |r| {
                let mut v = String::new();
                r.read_to_string(&mut v)?;
                Ok(v)
            })
            .unwrap();
        assert_eq!(got, "abc");
        s.pipe_in(Cmd::new("cat"), |w| Ok(w.write_all(b"x")?))
            .unwrap();
        assert!(s.pipe_in(Cmd::new("false"), |_| Ok(())).is_err());
    }
}

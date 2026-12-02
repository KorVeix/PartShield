//! La barra de progreso, sin GTK: qué fracción del trabajo va hecha, a qué
//! velocidad y cuánto falta, a partir de los bytes que cuenta el motor.
//!
//! El trabajo se reparte en partes (una partición, la comprobación previa a
//! restaurar…), cada una con un peso en bytes. Dentro de una parte, cada
//! fase del motor ocupa un tramo fijo de su barra.

use std::time::{Duration, Instant};

use partshield_core::cmd::{Phase, Progress};
use partshield_core::detect::devices::human_size;

/// Tramo de la barra de una parte que ocupa una fase: de `from` a `to`,
/// entre 0 y 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stage {
    pub phase: Phase,
    pub from: f64,
    pub to: f64,
    /// Qué se está haciendo, dicho para personas.
    pub what: &'static str,
}

const fn stage(phase: Phase, from: f64, to: f64, what: &'static str) -> Stage {
    Stage {
        phase,
        from,
        to,
        what,
    }
}

/// Copia de una partición sector a sector: leerla, releer el archivo para
/// su hash y restaurarla aparte. El resto (fsck, montaje, muestra) no
/// cuenta bytes y llega al terminar la parte.
pub const COPY_RAW: &[Stage] = &[
    stage(Phase::Copy, 0.0, 0.45, "Copiando"),
    stage(
        Phase::CheckFile,
        0.45,
        0.50,
        "Comprobando el archivo de la copia",
    ),
    stage(
        Phase::Restore,
        0.50,
        0.94,
        "Restaurando aparte para comprobar",
    ),
];

/// Copia de un Btrfs con `btrfs send`: enviar, recibir aparte y comparar el
/// contenido. Entre medias, `btrfs check` y `scrub` no cuentan bytes.
pub const COPY_BTRFS: &[Stage] = &[
    stage(Phase::Copy, 0.0, 0.45, "Copiando"),
    stage(
        Phase::Restore,
        0.45,
        0.75,
        "Restaurando aparte para comprobar",
    ),
    stage(Phase::Compare, 0.82, 0.97, "Comparando con el original"),
];

/// Comprobar los archivos de la copia antes de restaurar nada.
pub const CHECK_FILES: &[Stage] = &[stage(
    Phase::CheckFile,
    0.0,
    1.0,
    "Comprobando los archivos de la copia",
)];

/// Restaurar una partición: se relee su archivo y se escribe.
pub const RESTORE_PART: &[Stage] = &[
    stage(Phase::CheckFile, 0.0, 0.12, "Comprobando el archivo"),
    stage(Phase::Restore, 0.12, 0.98, "Restaurando"),
];

/// Un paso sin bytes que contar (escribir la tabla de particiones).
pub const NO_BYTES: &[Stage] = &[];

/// Una parte del trabajo.
#[derive(Debug, Clone)]
pub struct Part {
    /// Peso frente a las demás partes, en bytes.
    pub weight: u64,
    pub stages: &'static [Stage],
    /// Total supuesto para una fase que no dice el suyo (un `btrfs send`).
    pub estimate: Option<u64>,
}

impl Part {
    pub fn new(weight: u64, stages: &'static [Stage]) -> Self {
        Self {
            weight: weight.max(1),
            stages,
            estimate: None,
        }
    }

    pub fn with_estimate(mut self, bytes: u64) -> Self {
        self.estimate = Some(bytes.max(1));
        self
    }
}

/// Con un total supuesto, la fase nunca llega sola al final de su tramo.
const ESTIMATE_CEILING: f64 = 0.97;
/// Antes de esto no se dice cuánto falta: la cuenta sería ruido.
const ETA_MIN_ELAPSED: Duration = Duration::from_secs(15);
const ETA_MIN_FRACTION: f64 = 0.02;
/// Ventana para medir la velocidad.
const RATE_WINDOW: Duration = Duration::from_secs(2);

pub struct Meter {
    parts: Vec<Part>,
    total_weight: u64,
    /// Peso de las partes terminadas.
    done_weight: u64,
    current: Option<usize>,
    /// Fracción de la parte en curso: nunca baja.
    within: f64,
    /// Fracción total ya enseñada: nunca baja.
    best: f64,
    finished: bool,
    last: Option<Progress>,
    /// Punto de partida de la medida de velocidad.
    mark: Option<(Phase, u64, Instant)>,
    rate: Option<f64>,
}

impl Meter {
    pub fn new(parts: Vec<Part>) -> Self {
        Self {
            total_weight: parts.iter().map(|p| p.weight).sum::<u64>().max(1),
            parts,
            done_weight: 0,
            current: None,
            within: 0.0,
            best: 0.0,
            finished: false,
            last: None,
            mark: None,
            rate: None,
        }
    }

    /// Empieza la parte `index`; las anteriores se dan por terminadas.
    pub fn start(&mut self, index: usize) {
        self.done_weight = self.parts.iter().take(index).map(|p| p.weight).sum();
        self.current = (index < self.parts.len()).then_some(index);
        self.within = 0.0;
        self.last = None;
        self.mark = None;
        self.rate = None;
    }

    /// La parte `index` resulta ser otra cosa de lo previsto (un Btrfs que
    /// se copia sector a sector): cambia su peso y su reparto.
    pub fn set_part(&mut self, index: usize, part: Part) {
        let Some(slot) = self.parts.get_mut(index) else {
            return;
        };
        *slot = part;
        self.total_weight = self.parts.iter().map(|p| p.weight).sum::<u64>().max(1);
        self.done_weight = match self.current {
            Some(cur) => self.parts.iter().take(cur).map(|p| p.weight).sum(),
            None => self.done_weight,
        };
        if self.current == Some(index) {
            self.within = 0.0;
        }
    }

    /// La parte `index` ha terminado.
    pub fn done(&mut self, index: usize) {
        self.start(index + 1);
    }

    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// Bytes contados por el motor en la parte en curso.
    pub fn on(&mut self, p: Progress, now: Instant) {
        let Some(part) = self.current.and_then(|i| self.parts.get(i)) else {
            return;
        };
        if let Some(st) = part.stages.iter().find(|st| st.phase == p.phase) {
            let frac = match (p.total, part.estimate) {
                (Some(0), _) => 1.0,
                (Some(t), _) => (p.done as f64 / t as f64).min(1.0),
                (None, Some(e)) => (p.done as f64 / e as f64).min(ESTIMATE_CEILING),
                (None, None) => 0.0,
            };
            // En una serie (comparar cada subvolumen), esta operación es
            // una de varias: ocupa su trozo de la fase.
            let frac = match p.step {
                Some((k, n)) if n > 0 => (k.min(n - 1) as f64 + frac) / n as f64,
                _ => frac,
            };
            self.within = self.within.max(st.from + (st.to - st.from) * frac);
        }
        match self.mark {
            Some((phase, from, at)) if phase == p.phase && p.done >= from => {
                let dt = now.duration_since(at);
                if dt >= RATE_WINDOW {
                    self.rate = Some((p.done - from) as f64 / dt.as_secs_f64());
                    self.mark = Some((p.phase, p.done, now));
                }
            }
            _ => {
                self.mark = Some((p.phase, p.done, now));
                self.rate = None;
            }
        }
        self.last = Some(p);
    }

    /// Fracción total hecha, entre 0 y 1. Solo vale 1 al terminar.
    pub fn fraction(&mut self) -> f64 {
        if self.finished {
            return 1.0;
        }
        let weight = self
            .current
            .and_then(|i| self.parts.get(i))
            .map_or(0, |p| p.weight);
        let f = (self.done_weight as f64 + weight as f64 * self.within) / self.total_weight as f64;
        self.best = self.best.max(f.min(0.999));
        self.best
    }

    /// Lo que falta, si ya se puede calcular con algún sentido.
    pub fn remaining(&mut self, elapsed: Duration) -> Option<Duration> {
        let f = self.fraction();
        if self.finished || elapsed < ETA_MIN_ELAPSED || f < ETA_MIN_FRACTION {
            return None;
        }
        Some(Duration::from_secs_f64(
            elapsed.as_secs_f64() * (1.0 - f) / f,
        ))
    }

    /// Si la parte en curso ya ha pasado de copiar a comprobar.
    pub fn checking(&self) -> bool {
        self.last.is_some_and(|p| p.phase != Phase::Copy)
    }

    /// Qué se está haciendo con los bytes, dicho para personas:
    /// «Copiando: 12 GiB de 116 GiB · 410 MiB/s».
    pub fn detail(&self) -> Option<String> {
        let p = self.last?;
        let what = self
            .current
            .and_then(|i| self.parts.get(i))
            .and_then(|part| part.stages.iter().find(|st| st.phase == p.phase))
            .map_or(
                match p.phase {
                    Phase::Copy => "Copiando",
                    Phase::CheckFile => "Comprobando el archivo",
                    Phase::Restore => "Restaurando",
                    Phase::Compare => "Comparando con el original",
                },
                |st| st.what,
            );
        let mut s = match p.total {
            Some(t) => format!("{what}: {} de {}", human_size(p.done), human_size(t)),
            None => format!("{what}: {}", human_size(p.done)),
        };
        if let Some(r) = self.rate.filter(|r| *r >= 1.0) {
            s.push_str(&format!(" · {}/s", human_size(r as u64)));
        }
        Some(s)
    }
}

/// Una línea de «Ver detalles»: los comandos con `$`, las notas del motor
/// (lo que hace sin lanzar ningún programa) tal cual, con su `#`.
pub fn log_line(line: &str) -> String {
    if line.starts_with(partshield_core::cmd::NOTE_PREFIX) {
        format!("{line}\n")
    } else {
        format!("$ {line}\n")
    }
}

/// «45 %» y, si se sabe, «quedan unos 12 min».
pub fn bar_text(fraction: f64, remaining: Option<Duration>) -> String {
    let pct = if fraction >= 1.0 {
        100
    } else {
        ((fraction * 100.0).floor() as u32).min(99)
    };
    match remaining {
        Some(r) => format!("{pct}% · {}", remaining_text(r)),
        None => format!("{pct}%"),
    }
}

fn remaining_text(r: Duration) -> String {
    let secs = r.as_secs();
    match secs {
        0..=59 => "queda menos de 1 min".into(),
        60..=3599 => format!("quedan unos {} min", secs.div_ceil(60)),
        _ => format!("quedan unas {} h {:02} min", secs / 3600, secs / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(phase: Phase, done: u64, total: Option<u64>) -> Progress {
        Progress {
            phase,
            done,
            total,
            step: None,
        }
    }

    #[test]
    fn comparing_several_subvolumes_moves_the_bar_through_all_of_them() {
        // Siete subvolúmenes: antes el primero llenaba el tramo de comparar
        // y los otros seis no movían la barra.
        let mut m = Meter::new(vec![Part::new(1000, COPY_BTRFS)]);
        let t0 = Instant::now();
        m.start(0);
        let step = |k: u32, done: u64| Progress {
            phase: Phase::Compare,
            done,
            total: Some(100),
            step: Some((k, 7)),
        };
        let mut seen = Vec::new();
        for k in 0..7 {
            m.on(step(k, 50), t0);
            seen.push(m.fraction());
            m.on(step(k, 100), t0);
            seen.push(m.fraction());
        }
        assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
        // El primero entero es un séptimo del tramo 0.82–0.97, no todo.
        let first_done = 0.82 + 0.15 / 7.0;
        assert!((seen[1] - first_done).abs() < 1e-9, "{}", seen[1]);
        assert!((seen[13] - 0.97).abs() < 1e-9, "{}", seen[13]);
    }

    #[test]
    fn a_btrfs_copied_sector_by_sector_gets_the_raw_bar() {
        let gib = 1u64 << 30;
        // Un Btrfs de 100 GiB con 20 usados, tras una EFI ya hecha.
        let mut m = Meter::new(vec![
            Part::new(gib, COPY_RAW),
            Part::new(20 * gib, COPY_BTRFS).with_estimate(20 * gib),
        ]);
        let t0 = Instant::now();
        m.start(0);
        m.done(0);
        // No admite `btrfs send`: se copia entero, y pesa los 100 GiB.
        m.set_part(1, Part::new(100 * gib, COPY_RAW));
        m.on(p(Phase::Copy, 50 * gib, Some(100 * gib)), t0);
        let half = (1.0 + 100.0 * 0.225) / 101.0;
        assert!((m.fraction() - half).abs() < 1e-6, "{}", m.fraction());
        // La relectura del archivo, que el reparto de Btrfs no tenía, cuenta.
        m.on(p(Phase::Copy, 100 * gib, Some(100 * gib)), t0);
        let before = m.fraction();
        m.on(p(Phase::CheckFile, 10, Some(10)), t0);
        assert!(m.fraction() > before);
    }

    #[test]
    fn a_large_partition_moves_the_bar_while_it_copies() {
        // EFI de 200 MiB y Windows de 116 GiB: antes la barra se quedaba
        // clavada en el 20 % durante toda la copia de Windows.
        let (mib, gib) = (1u64 << 20, 1u64 << 30);
        let mut m = Meter::new(vec![
            Part::new(200 * mib, COPY_RAW),
            Part::new(116 * gib, COPY_RAW),
        ]);
        let t0 = Instant::now();
        m.start(0);
        m.done(0);
        let after_efi = m.fraction();
        assert!(after_efi < 0.01, "{after_efi}");
        m.on(p(Phase::Copy, 58 * gib, Some(116 * gib)), t0);
        let half_copied = m.fraction();
        assert!((half_copied - 0.226).abs() < 0.01, "{half_copied}");
        m.on(p(Phase::Copy, 116 * gib, Some(116 * gib)), t0);
        m.on(p(Phase::Restore, 58 * gib, Some(116 * gib)), t0);
        let half_restored = m.fraction();
        assert!((half_restored - 0.72).abs() < 0.01, "{half_restored}");
        m.done(1);
        assert!(m.fraction() < 1.0, "solo llega al 100 % al terminar");
        m.finish();
        assert_eq!(m.fraction(), 1.0);
    }

    #[test]
    fn details_show_commands_and_engine_notes_apart() {
        assert_eq!(
            log_line("losetup --detach /dev/loop1"),
            "$ losetup --detach /dev/loop1\n"
        );
        assert_eq!(
            log_line("# comprobando el hash de x.raw.zst"),
            "# comprobando el hash de x.raw.zst\n"
        );
    }

    #[test]
    fn the_bar_never_goes_back() {
        let mut m = Meter::new(vec![Part::new(100, RESTORE_PART)]);
        let t0 = Instant::now();
        m.start(0);
        m.on(p(Phase::Restore, 80, Some(100)), t0);
        let high = m.fraction();
        // Otro archivo de la misma parte vuelve a empezar su cuenta.
        m.on(p(Phase::CheckFile, 1, Some(100)), t0);
        m.on(p(Phase::Restore, 5, Some(100)), t0);
        assert_eq!(m.fraction(), high);
    }

    #[test]
    fn an_unknown_total_uses_the_estimate_and_never_fills_its_stage() {
        let gib = 1u64 << 30;
        let mut m = Meter::new(vec![Part::new(50 * gib, COPY_BTRFS).with_estimate(50 * gib)]);
        let t0 = Instant::now();
        m.start(0);
        m.on(p(Phase::Copy, 25 * gib, None), t0);
        assert!((m.fraction() - 0.225).abs() < 0.001);
        // El send resulta mayor de lo supuesto: se queda cerca del final
        // del tramo, sin pasarse.
        m.on(p(Phase::Copy, 80 * gib, None), t0);
        let f = m.fraction();
        assert!(f < 0.45 && f > 0.43, "{f}");
        // Sin estimación no se inventa nada.
        let mut blind = Meter::new(vec![Part::new(gib, COPY_BTRFS)]);
        blind.start(0);
        blind.on(p(Phase::Copy, gib, None), t0);
        assert_eq!(blind.fraction(), 0.0);
        assert_eq!(blind.detail().as_deref(), Some("Copiando: 1.0 GiB"));
    }

    #[test]
    fn rate_and_time_left_come_from_what_was_measured() {
        let (mib, gib) = (1u64 << 20, 1u64 << 30);
        let mut m = Meter::new(vec![Part::new(100 * gib, CHECK_FILES)]);
        let t0 = Instant::now();
        m.start(0);
        m.on(p(Phase::CheckFile, 0, Some(100 * gib)), t0);
        assert_eq!(m.remaining(Duration::from_secs(5)), None);
        // 400 MiB/s durante 25 s: 10 GiB hechos, quedan 90.
        m.on(
            p(Phase::CheckFile, 400 * 25 * mib, Some(100 * gib)),
            t0 + Duration::from_secs(25),
        );
        let detail = m.detail().unwrap();
        assert!(
            detail.starts_with("Comprobando los archivos de la copia: 9.8 GiB de 100 GiB")
                && detail.ends_with("· 400 MiB/s"),
            "{detail}"
        );
        let left = m.remaining(Duration::from_secs(25)).unwrap().as_secs();
        assert!((225..=235).contains(&left), "{left}");
        let f = m.fraction();
        assert_eq!(
            bar_text(f, Some(Duration::from_secs(left))),
            "9% · quedan unos 4 min"
        );
        assert_eq!(bar_text(1.0, None), "100%");
        assert_eq!(bar_text(0.9999, None), "99%");
        assert_eq!(
            bar_text(0.5, Some(Duration::from_secs(2 * 3600 + 5 * 60))),
            "50% · quedan unas 2 h 05 min"
        );
    }
}

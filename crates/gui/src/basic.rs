//! Modo sencillo: inicio con dos botones, copia en tres pasos (qué, dónde,
//! empezar) y una barra de progreso. Lo técnico queda en el modo avanzado.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};
use partshield_core::detect::devices::{human_size, Disk, Volume};
use partshield_core::types::{Report, Verdict};

use crate::model::{self, Destination, PartResult, PlanEvent, PlanItem};
use crate::progress::{self, Meter, Part};
use crate::{disks_page, error_status, group, header, plain_row, result_view};

pub const CSS: &str = "
/* El verde del logo como color de acento (libadwaita 1.6+ y anteriores). */
:root { --accent-bg-color: #1f7a57; --accent-color: #1f7a57; }
@define-color accent_bg_color #1f7a57;
@define-color accent_color #1f7a57;
.hero-title { font-size: 2.4em; font-weight: 800; }
.action-card { padding: 28px 24px; }
.action-card .card-title { font-size: 1.35em; font-weight: 700; }
.action-card.compact { padding: 14px 16px; }
.action-card.compact .card-title { font-size: 1.15em; }
.action-card.primary { background-color: @accent_bg_color; color: @accent_fg_color; }
.action-card.primary:hover { background-image: image(alpha(currentColor, 0.08)); }
.action-card.primary .dim-label { opacity: 0.85; }
.step-title { font-size: 1.1em; font-weight: 700; }
.verdict-ok { color: @success_color; }
.verdict-warn { color: @warning_color; }
.verdict-bad { color: @error_color; }
";

// ------------------------------------------------------------------ inicio

/// La pantalla de inicio y su interruptor «Avanzado», que también mueve la
/// bienvenida.
pub fn home_page(
    app: &adw::Application,
    nav: &adw::NavigationView,
) -> (adw::NavigationPage, gtk::Switch) {
    let toolbar = adw::ToolbarView::new();
    let head = header(app);
    head.pack_start(&tools_button());
    let advanced = gtk::Switch::builder().valign(gtk::Align::Center).build();
    let adv_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    adv_box.append(&gtk::Label::new(Some("Avanzado")));
    adv_box.append(&advanced);
    adv_box.set_tooltip_text(Some(
        "Muestra todo: superbloque, modos de copia, subvolúmenes y comandos",
    ));
    head.pack_end(&adv_box);
    toolbar.add_top_bar(&head);

    let icon = logo(96);
    let title = gtk::Label::new(Some("PartShield"));
    title.add_css_class("hero-title");
    let tagline = gtk::Label::new(Some(
        "Copias de seguridad que se restauran y se comprueban antes de darlas por buenas.",
    ));
    tagline.add_css_class("dim-label");
    tagline.set_wrap(true);
    tagline.set_justify(gtk::Justification::Center);

    let backup = action_card(
        "document-save-symbolic",
        "Hacer copia",
        "Elige el disco o las particiones y dónde guardarlas",
    );
    backup.add_css_class("primary");
    let restore = action_card(
        "document-revert-symbolic",
        "Restaurar",
        "Devuelve un disco a como estaba al hacer la copia",
    );
    let cards = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(18)
        .homogeneous(true)
        .margin_top(24)
        .build();
    cards.append(&backup);
    cards.append(&restore);

    let col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .valign(gtk::Align::Center)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build();
    col.append(&icon);
    col.append(&title);
    col.append(&tagline);
    col.append(&cards);
    let clamp = adw::Clamp::builder().maximum_size(720).child(&col).build();
    toolbar.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .child(&clamp)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build(),
    ));

    {
        let (app, nav, advanced) = (app.clone(), nav.clone(), advanced.clone());
        backup.connect_clicked(move |_| {
            if advanced.is_active() {
                nav.push(&disks_page(&app, &nav));
            } else {
                nav.push(&copy_page(&app, &nav));
            }
        });
    }
    {
        let (app, nav) = (app.clone(), nav.clone());
        restore.connect_clicked(move |_| nav.push(&crate::restore_ui::restore_page(&app, &nav)));
    }
    let page = adw::NavigationPage::builder()
        .title("PartShield")
        .tag("inicio")
        .child(&toolbar)
        .build();
    (page, advanced)
}

// -------------------------------------------------------------- bienvenida

/// Los textos de la bienvenida. En inglés: es lo primero que ve quien
/// arranca el USB, y el resto de la interfaz aún está solo en español.
pub struct Welcome {
    pub title: &'static str,
    pub what: &'static str,
    pub how_title: &'static str,
    pub steps: [&'static str; 3],
    pub language: &'static str,
    pub choose: &'static str,
    /// (título, explicación) de cada camino.
    pub normal: (&'static str, &'static str),
    pub advanced: (&'static str, &'static str),
    pub later: &'static str,
}

pub const WELCOME: Welcome = Welcome {
    title: "Welcome to PartShield",
    what: "PartShield backs up a whole disk, or just the partitions you choose, to another \
           drive. A backup is only called good after it has been restored to scratch space, \
           checked and compared with the original.",
    how_title: "How to use it",
    steps: [
        "Back up: choose what to copy and where to save it, then start. One bar shows the \
         progress.",
        "Read the result: green means verified, amber means not fully verified, red means \
         don\u{2019}t trust that backup.",
        "Restore: choose a backup and the disk to write it to, and confirm with that \
         disk\u{2019}s serial number. Everything on that disk is erased.",
    ],
    language: "The rest of the interface is in Spanish for now: \u{201c}Hacer copia\u{201d} \
               is Back up and \u{201c}Restaurar\u{201d} is Restore.",
    choose: "How do you want to work?",
    normal: ("Normal mode", "Three steps and safe defaults. Recommended."),
    advanced: (
        "Advanced mode",
        "Also shows the superblock, the backup modes, the subvolumes and every command \
         that runs.",
    ),
    later: "You can change this at any time with the \u{201c}Avanzado\u{201d} switch at the \
            top of the home screen.",
};

/// La bienvenida que sale al arrancar: qué hace PartShield, cómo se usa y
/// dos caminos, modo normal y modo avanzado. Elegir uno pone el interruptor
/// «Avanzado» de la pantalla de inicio y cierra.
pub fn welcome_dialog(advanced: &gtk::Switch) -> adw::Dialog {
    let w = &WELCOME;
    let dialog = adw::Dialog::builder()
        .title("PartShield")
        .content_width(660)
        .build();

    let wrapped = |text: &str| {
        let l = gtk::Label::new(Some(text));
        l.set_wrap(true);
        l.set_xalign(0.0);
        l
    };
    let title = gtk::Label::new(Some(w.title));
    title.add_css_class("title-1");
    let what = wrapped(w.what);
    what.set_justify(gtk::Justification::Center);
    what.set_xalign(0.5);

    let how = gtk::Label::new(Some(w.how_title));
    how.add_css_class("heading");
    how.set_xalign(0.0);
    how.set_margin_top(6);
    let steps = gtk::Box::new(gtk::Orientation::Vertical, 6);
    for (i, text) in w.steps.iter().enumerate() {
        let n = gtk::Label::new(Some(&format!("{}.", i + 1)));
        n.add_css_class("heading");
        n.set_valign(gtk::Align::Start);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&n);
        let t = wrapped(text);
        t.set_hexpand(true);
        row.append(&t);
        steps.append(&row);
    }
    let language = wrapped(w.language);
    language.add_css_class("dim-label");

    let choose = gtk::Label::new(Some(w.choose));
    choose.add_css_class("heading");
    choose.set_margin_top(6);
    let normal = action_card("object-select-symbolic", w.normal.0, w.normal.1);
    normal.add_css_class("primary");
    let expert = action_card("preferences-system-symbolic", w.advanced.0, w.advanced.1);
    // Más bajas que las del inicio: la bienvenida tiene que caber entera
    // en la pantalla de un portátil.
    for card in [&normal, &expert] {
        card.add_css_class("compact");
        if let Some(icon) = card
            .child()
            .and_then(|b| b.first_child())
            .and_downcast::<gtk::Image>()
        {
            icon.set_pixel_size(28);
        }
    }
    let cards = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(18)
        .homogeneous(true)
        .build();
    cards.append(&normal);
    cards.append(&expert);
    let later = wrapped(w.later);
    later.add_css_class("dim-label");
    later.add_css_class("caption");
    later.set_justify(gtk::Justification::Center);
    later.set_xalign(0.5);

    let col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(4)
        .margin_bottom(18)
        .margin_start(24)
        .margin_end(24)
        .build();
    col.append(&logo(48));
    col.append(&title);
    col.append(&what);
    col.append(&how);
    col.append(&steps);
    col.append(&language);
    col.append(&choose);
    col.append(&later);
    col.append(&cards);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .child(&col)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .build(),
    ));
    dialog.set_child(Some(&toolbar));

    for (button, on) in [(&normal, false), (&expert, true)] {
        let (dialog, advanced) = (dialog.clone(), advanced.clone());
        button.connect_clicked(move |_| {
            advanced.set_active(on);
            dialog.close();
        });
    }
    dialog.set_default_widget(Some(&normal));
    dialog
}

#[cfg(test)]
mod welcome_tests {
    use super::*;

    #[test]
    fn welcome_is_in_english_and_offers_normal_and_advanced_mode() {
        let w = &WELCOME;
        assert_eq!(w.normal.0, "Normal mode");
        assert_eq!(w.advanced.0, "Advanced mode");
        // Qué hace, cómo se usa (copiar, leer el resultado, restaurar) y
        // que restaurar borra el disco.
        assert!(w.what.contains("backs up") && w.what.contains("restored"));
        assert!(w.steps[0].starts_with("Back up"));
        assert!(w.steps[2].starts_with("Restore") && w.steps[2].contains("erased"));
        // Nada en español salvo los nombres de los botones que señala.
        let all = [
            w.title,
            w.what,
            w.how_title,
            w.steps[0],
            w.steps[1],
            w.steps[2],
            w.choose,
            w.normal.0,
            w.normal.1,
            w.advanced.0,
            w.advanced.1,
        ]
        .join(" ");
        for spanish in ["copia", "disco", "particiones", "restaurar", "modo"] {
            assert!(
                !all.to_lowercase().contains(spanish),
                "queda español: {spanish}"
            );
        }
        for named in ["Hacer copia", "Restaurar"] {
            assert!(w.language.contains(named));
        }
        assert!(w.later.contains("Avanzado"));
    }
}

/// El logo (assets/logo.svg), dibujado al doble de tamaño para pantallas
/// HiDPI. Sin el cargador SVG de gdk-pixbuf, un icono genérico.
fn logo(size: i32) -> gtk::Image {
    let svg = include_bytes!("../../../assets/logo.svg");
    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    loader.set_size(size * 2, size * 2);
    let pixbuf = loader
        .write(svg)
        .and_then(|_| loader.close())
        .ok()
        .and_then(|_| loader.pixbuf());
    let img = match pixbuf {
        Some(p) => gtk::Image::from_paintable(Some(&gtk::gdk::Texture::for_pixbuf(&p))),
        None => gtk::Image::from_icon_name("drive-harddisk-symbolic"),
    };
    img.set_pixel_size(size);
    img
}

fn action_card(icon: &str, title: &str, text: &str) -> gtk::Button {
    let img = gtk::Image::from_icon_name(icon);
    img.set_pixel_size(48);
    let t = gtk::Label::new(Some(title));
    t.add_css_class("card-title");
    let d = gtk::Label::new(Some(text));
    d.set_wrap(true);
    d.set_justify(gtk::Justification::Center);
    d.set_max_width_chars(28);
    d.add_css_class("dim-label");
    let b = gtk::Box::new(gtk::Orientation::Vertical, 10);
    b.append(&img);
    b.append(&t);
    b.append(&d);
    let button = gtk::Button::builder().child(&b).build();
    button.add_css_class("card");
    button.add_css_class("action-card");
    button
}

/// Una herramienta del menú «Herramientas».
struct Tool {
    icon: &'static str,
    label: &'static str,
    tip: &'static str,
    /// Programa que tiene que estar instalado.
    program: &'static str,
    /// Argumentos del programa.
    args: &'static [&'static str],
    /// Es de terminal: se abre dentro de un emulador de terminal.
    terminal: bool,
}

/// Apartados del menú, con sus herramientas.
const TOOLS: &[(&str, &[Tool])] = &[
    (
        "Particiones",
        &[Tool {
            icon: "drive-multidisk-symbolic",
            label: "GParted",
            tip: "Crear, borrar, mover o formatear particiones",
            program: "gparted",
            args: &[],
            terminal: false,
        }],
    ),
    (
        "Recuperar datos",
        &[
            Tool {
                icon: "edit-find-symbolic",
                label: "TestDisk: particiones perdidas",
                tip: "Busca particiones borradas y repara la tabla de particiones",
                program: "testdisk",
                args: &[],
                terminal: true,
            },
            Tool {
                icon: "folder-pictures-symbolic",
                label: "PhotoRec: archivos borrados",
                tip: "Recupera fotos, documentos y otros archivos borrados",
                program: "photorec",
                args: &[],
                terminal: true,
            },
            Tool {
                icon: "drive-harddisk-symbolic",
                label: "ddrescue: disco que falla",
                tip: "Saca una imagen de un disco con errores de lectura, insistiendo \
                      solo donde falla",
                program: "ddrescue",
                args: &[],
                terminal: true,
            },
        ],
    ),
];

/// Emuladores de terminal que valen dentro de la sesión, por orden.
const TERMINALS: &[&str] = &["foot", "xterm"];

/// Letra de la terminal de la ISO.
const FOOT_FONT: &str = "--font=monospace:size=13";

/// Guion de la ISO que explica ddrescue y deja una consola abierta.
const DDRESCUE_GUIDE: &str = "/usr/lib/partshield/ddrescue-guide.sh";

/// Ruta de `program` si está instalado (también en sbin, que no siempre
/// está en el PATH).
pub(crate) fn find_program(program: &str) -> Option<PathBuf> {
    find_program_in(program, std::env::var_os("PATH").as_deref())
}

fn find_program_in(program: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let extra = ["/usr/local/sbin", "/usr/sbin", "/sbin"].map(PathBuf::from);
    path.map(|p| std::env::split_paths(p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(extra)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

/// El comando que lanza `tool`: el programa tal cual, o dentro de la
/// terminal si es de consola. `None` si falta el programa o la terminal.
fn tool_command(
    tool: &Tool,
    find: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<(PathBuf, Vec<std::ffi::OsString>)> {
    let program = find(tool.program)?;
    if !tool.terminal {
        return Some((program, tool.args.iter().map(Into::into).collect()));
    }
    let terminal = TERMINALS.iter().find_map(|t| find(t))?;
    // ddrescue no tiene menús: se abre una consola con las instrucciones.
    let guide = Path::new(DDRESCUE_GUIDE);
    let inner: Vec<std::ffi::OsString> = if tool.program == "ddrescue" && guide.is_file() {
        vec![guide.into()]
    } else if tool.program == "ddrescue" {
        vec![
            "sh".into(),
            "-c".into(),
            "ddrescue --help; exec bash".into(),
        ]
    } else {
        std::iter::once(program.into_os_string())
            .chain(tool.args.iter().map(Into::into))
            .collect()
    };
    // La letra por defecto de foot (8 puntos) se queda pequeña a pantalla
    // completa.
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    if terminal.file_name().is_some_and(|n| n == "foot") {
        args.push(FOOT_FONT.into());
    }
    args.push("-e".into());
    args.extend(inner);
    Some((terminal, args))
}

/// Menú «Herramientas»: particiones y recuperación de datos. Lo que no
/// esté instalado sale apagado.
fn tools_button() -> gtk::MenuButton {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
    list.set_margin_top(6);
    list.set_margin_bottom(6);
    list.set_margin_start(6);
    list.set_margin_end(6);
    let pop = gtk::Popover::builder().child(&list).build();
    for (section, tools) in TOOLS {
        let title = gtk::Label::new(Some(section));
        title.set_halign(gtk::Align::Start);
        title.add_css_class("heading");
        title.add_css_class("dim-label");
        title.set_margin_top(6);
        title.set_margin_start(6);
        list.append(&title);
        for tool in *tools {
            let item = gtk::Button::builder()
                .child(
                    &adw::ButtonContent::builder()
                        .icon_name(tool.icon)
                        .label(tool.label)
                        .halign(gtk::Align::Start)
                        .build(),
                )
                .build();
            item.add_css_class("flat");
            match tool_command(tool, &find_program) {
                Some((program, args)) => {
                    item.set_tooltip_text(Some(tool.tip));
                    let pop = pop.clone();
                    item.connect_clicked(move |_| {
                        pop.popdown();
                        // Se espera en otro hilo: sin recogerlo, el proceso
                        // quedaría como zombi al cerrarse.
                        if let Ok(mut child) =
                            std::process::Command::new(&program).args(&args).spawn()
                        {
                            std::thread::spawn(move || {
                                let _ = child.wait();
                            });
                        }
                    });
                }
                None => {
                    item.set_sensitive(false);
                    item.set_tooltip_text(Some("No está en esta versión de la ISO"));
                }
            }
            list.append(&item);
        }
    }
    gtk::MenuButton::builder()
        .label("Herramientas")
        .popover(&pop)
        .build()
}

// ------------------------------------------------------------------- copia

/// Un disco con su casilla y las de sus particiones.
struct DiskPick {
    disk: Disk,
    check: gtk::CheckButton,
    parts: Vec<(Volume, gtk::CheckButton)>,
}

impl DiskPick {
    fn chosen(&self) -> impl Iterator<Item = &Volume> {
        self.parts
            .iter()
            .filter(|(_, c)| c.is_active())
            .map(|(v, _)| v)
    }

    /// Entero = marcadas todas las que se marcan con el disco.
    fn whole(&self) -> bool {
        self.parts.iter().any(|(_, c)| c.is_active())
            && self
                .parts
                .iter()
                .all(|(v, c)| c.is_active() || !model::checked_with_disk(v))
    }
}

#[derive(Default)]
struct Form {
    disks: Vec<Disk>,
    picks: Vec<DiskPick>,
    dests: Vec<(Destination, gtk::CheckButton)>,
    dest_rows: Vec<adw::ActionRow>,
    radio_anchor: Option<gtk::CheckButton>,
    /// Libre medido de cada destino (`None`: no se pudo medir).
    free: std::collections::HashMap<PathBuf, Option<u64>>,
}

impl Form {
    fn items(&self) -> Vec<PlanItem> {
        self.picks
            .iter()
            .flat_map(|p| p.chosen().map(PlanItem::new))
            .collect()
    }

    fn sources(&self) -> Vec<PathBuf> {
        self.picks
            .iter()
            .filter(|p| p.chosen().next().is_some())
            .map(|p| p.disk.path.clone())
            .collect()
    }

    fn dest(&self) -> Option<&Destination> {
        self.dests
            .iter()
            .find(|(_, c)| c.is_active())
            .map(|(d, _)| d)
    }
}

pub fn copy_page(app: &adw::Application, nav: &adw::NavigationView) -> adw::NavigationPage {
    let toolbar = adw::ToolbarView::new();
    let head = header(app);
    // Vuelve a leer los discos sin salir de la pantalla: para un disco
    // externo que se conecta después de entrar.
    let refresh = gtk::Button::builder()
        .child(
            &adw::ButtonContent::builder()
                .icon_name("view-refresh-symbolic")
                .label("Actualizar discos")
                .build(),
        )
        .tooltip_text("Vuelve a buscar discos: úsalo tras conectar uno")
        .build();
    head.pack_start(&refresh);
    toolbar.add_top_bar(&head);
    toolbar.set_content(Some(&copy_content(app, nav)));
    {
        let (toolbar, app, nav) = (toolbar.clone(), app.clone(), nav.clone());
        refresh.connect_clicked(move |_| toolbar.set_content(Some(&copy_content(&app, &nav))));
    }
    adw::NavigationPage::builder()
        .title("Hacer copia")
        .child(&toolbar)
        .build()
}

/// El contenido de «Hacer copia», con los discos que hay ahora mismo.
fn copy_content(app: &adw::Application, nav: &adw::NavigationView) -> gtk::Widget {
    let page = adw::PreferencesPage::new();
    let form = Rc::new(RefCell::new(Form::default()));

    let what = step_group(
        "1",
        "¿Qué quieres copiar?",
        "Marca el disco entero o solo las particiones que quieras.",
    );
    page.add(&what);
    let dest = step_group(
        "2",
        "¿Dónde la guardo?",
        "En otro disco (un USB, por ejemplo). Se crea la carpeta partshield-copias y no se \
         borra nada de lo que haya.",
    );
    page.add(&dest);

    let summary = plain_row("", "");
    summary.add_prefix(&gtk::Image::from_icon_name("dialog-information-symbolic"));
    let go = gtk::Button::builder()
        .label("Copiar y comprobar")
        .halign(gtk::Align::Center)
        .margin_top(12)
        .build();
    go.add_css_class("pill");
    go.add_css_class("suggested-action");
    let start = step_group("3", "Empezar", "");
    start.add(&summary);
    let go_group = adw::PreferencesGroup::new();
    go_group.add(&go);
    page.add(&start);
    page.add(&go_group);

    let disks = match model::list_disks() {
        Ok((d, _)) => d,
        Err(e) => {
            return error_status("No se pudieron leer los discos", &format!("{e:#}"));
        }
    };
    let loops = std::env::var_os("PARTSHIELD_SANDBOX").is_some();
    let shown: Vec<Disk> = model::basic_disks(&disks, loops)
        .into_iter()
        .cloned()
        .collect();
    let default = model::default_disk(&shown.iter().collect::<Vec<_>>());
    form.borrow_mut().disks = disks;

    // Recalcula destinos, resumen y botón tras cada cambio.
    let refresh: Rc<dyn Fn()> = {
        let (form, dest, summary, go) = (form.clone(), dest.clone(), summary.clone(), go.clone());
        Rc::new(move || refresh_form(&form, &dest, &summary, &go))
    };

    if shown.is_empty() {
        what.add(&plain_row(
            "No hay discos que copiar",
            "Solo se ve el USB de PartShield. Conecta el disco y pulsa «Actualizar discos».",
        ));
    }
    let updating = Rc::new(Cell::new(false));
    for disk in shown {
        let pick = disk_rows(&what, disk, default.as_ref(), &updating, &refresh);
        form.borrow_mut().picks.push(pick);
    }
    refresh();

    {
        let (app, nav, form) = (app.clone(), nav.clone(), form.clone());
        go.connect_clicked(move |_| {
            let f = form.borrow();
            let Some(dest) = f.dest().cloned() else {
                return;
            };
            // Cada parte, situada en la tabla de su disco, y cada disco:
            // con eso se escribe el conjunto que luego lista «Restaurar».
            let mut items = Vec::new();
            let mut disks = Vec::new();
            for p in f.picks.iter().filter(|p| p.chosen().next().is_some()) {
                let partitioned = p.disk.volumes.iter().any(|v| v.path != p.disk.path);
                disks.push(model::PlanDisk::new(&p.disk, p.whole() && partitioned));
                items.extend(p.chosen().map(|v| PlanItem::new(v).on_disk(&p.disk.path)));
            }
            nav.push(&progress_page(&app, &nav, items, disks, dest));
        });
    }

    page.upcast()
}

fn step_group(n: &str, title: &str, text: &str) -> adw::PreferencesGroup {
    let g = group(
        &format!("{n} · {title}"),
        (!text.is_empty()).then_some(text),
    );
    g.add_css_class("step");
    g
}

/// Fila desplegable del disco con una casilla, y una fila con casilla por
/// partición. Marcar el disco marca sus particiones (menos la swap).
fn disk_rows(
    what: &adw::PreferencesGroup,
    disk: Disk,
    default: Option<&PathBuf>,
    updating: &Rc<Cell<bool>>,
    refresh: &Rc<dyn Fn()>,
) -> DiskPick {
    let is_default = default == Some(&disk.path);
    let exp = adw::ExpanderRow::new();
    exp.set_use_markup(false);
    exp.set_title(&model::disk_title(&disk));
    let mut sub = vec![disk.path.display().to_string()];
    if let Some(s) = &disk.serial {
        sub.push(format!("n.º de serie {s}"));
    }
    exp.set_subtitle(&sub.join(" · "));
    exp.add_prefix(&gtk::Image::from_icon_name(
        if disk.transport.as_deref() == Some("usb") || disk.removable {
            "drive-removable-media-symbolic"
        } else {
            "drive-harddisk-symbolic"
        },
    ));
    let check = gtk::CheckButton::new();
    check.set_valign(gtk::Align::Center);
    check.set_tooltip_text(Some("Disco entero"));
    exp.add_prefix(&check);
    exp.set_expanded(is_default);
    what.add(&exp);

    let mut parts = Vec::new();
    for v in disk.volumes.iter().filter(|v| v.depth == 0) {
        let c = gtk::CheckButton::new();
        c.set_valign(gtk::Align::Center);
        c.set_active(is_default && model::checked_with_disk(v));
        let row = plain_row(
            &format!("{} · {}", model::volume_title(v), human_size(v.size)),
            &part_hint(v),
        );
        row.add_prefix(&c);
        row.set_activatable_widget(Some(&c));
        exp.add_row(&row);
        parts.push((v.clone(), c));
    }
    let pick = DiskPick {
        disk,
        check: check.clone(),
        parts,
    };
    sync_disk_check(&pick.check, &pick.parts);

    let part_checks: Vec<(Volume, gtk::CheckButton)> = pick.parts.clone();
    {
        let (updating, refresh, parts) = (updating.clone(), refresh.clone(), part_checks.clone());
        check.connect_toggled(move |c| {
            if updating.get() {
                return;
            }
            updating.set(true);
            let on = c.is_active() || c.is_inconsistent();
            for (v, pc) in &parts {
                pc.set_active(on && model::checked_with_disk(v));
            }
            sync_disk_check(c, &parts);
            updating.set(false);
            refresh();
        });
    }
    for (_, pc) in &part_checks {
        let (updating, refresh, parts, check) = (
            updating.clone(),
            refresh.clone(),
            part_checks.clone(),
            check.clone(),
        );
        pc.connect_toggled(move |_| {
            if updating.get() {
                return;
            }
            updating.set(true);
            sync_disk_check(&check, &parts);
            updating.set(false);
            refresh();
        });
    }
    pick
}

/// Casilla del disco: marcada, vacía o a medias.
fn sync_disk_check(check: &gtk::CheckButton, parts: &[(Volume, gtk::CheckButton)]) {
    let any = parts.iter().any(|(_, c)| c.is_active());
    let all = any
        && parts
            .iter()
            .all(|(v, c)| c.is_active() || !model::checked_with_disk(v));
    check.set_inconsistent(any && !all);
    check.set_active(all);
}

fn part_hint(v: &Volume) -> String {
    if let Some(w) = model::volume_warning(v) {
        return format!("⚠ {w}");
    }
    let mut s = match v.fstype.as_deref() {
        _ if v.is_msr() => "No hace falta copiarla: no guarda datos".to_string(),
        Some("btrfs") => "Se copian los datos y se comprueba la copia restaurándola".to_string(),
        Some("crypto_LUKS") => "Se copia cifrada y entera, sector a sector".to_string(),
        Some("swap") => "No hace falta copiarla: el sistema la vuelve a crear".to_string(),
        _ => "Se copia entera, sector a sector, y se compara bit a bit".to_string(),
    };
    if let Some(m) = v.mountpoints.iter().find(|m| m.starts_with('/')) {
        s.push_str(&format!(" · montada en {m}"));
    }
    s
}

fn refresh_form(
    form: &Rc<RefCell<Form>>,
    dest: &adw::PreferencesGroup,
    summary: &adw::ActionRow,
    go: &gtk::Button,
) {
    let mut f = form.borrow_mut();
    let sources = f.sources();
    // Sin nada marcado no se ofrece destino: saldrían particiones del
    // mismo disco que luego se querrá copiar.
    let found = if sources.is_empty() {
        Vec::new()
    } else {
        model::destinations(&f.disks, &sources)
    };
    let nothing = sources.is_empty();
    let same = !f.dest_rows.is_empty()
        && found.len() == f.dests.len()
        && !(found.is_empty() && f.dest_rows.len() == 1)
        && found
            .iter()
            .zip(&f.dests)
            .all(|(a, (b, _))| a.device == b.device);
    if !same {
        let previous = f.dest().map(|d| d.device.clone());
        for r in f.dest_rows.drain(..) {
            dest.remove(&r);
        }
        let mut dests = Vec::new();
        // Ancla del grupo, nunca visible: con ella hasta un único destino se
        // dibuja como botón de radio y no se puede desmarcar.
        let anchor = gtk::CheckButton::new();
        for d in found {
            let radio = gtk::CheckButton::new();
            radio.set_valign(gtk::Align::Center);
            radio.set_group(Some(&anchor));
            let measured = model::measure_free(&d);
            f.free.insert(d.device.clone(), measured);
            let free = measured
                .map(|b| format!(" · {} libres", human_size(b)))
                .unwrap_or_default();
            let row = plain_row(
                &format!("{} · {}", d.disk, d.title()),
                &format!("{} · {}{free}", d.fstype, human_size(d.size)),
            );
            row.add_prefix(&radio);
            row.set_activatable_widget(Some(&radio));
            dest.add(&row);
            f.dest_rows.push(row);
            dests.push((d, radio));
        }
        let keep = dests
            .iter()
            .position(|(d, _)| Some(&d.device) == previous.as_ref())
            .unwrap_or(0);
        if let Some((_, r)) = dests.get(keep) {
            r.set_active(true);
        }
        if nothing {
            let row = plain_row("Primero marca qué quieres copiar", "");
            row.add_css_class("dim-label");
            dest.add(&row);
            f.dest_rows.push(row);
        } else if dests.is_empty() {
            let row = plain_row(
                "No hay dónde guardarla",
                "Conecta un disco USB con espacio libre (ext4, Btrfs, exFAT, NTFS…) y pulsa \
                 «Actualizar discos», arriba.",
            );
            row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
            dest.add(&row);
            f.dest_rows.push(row);
        }
        for (_, r) in &dests {
            let (form, dest, summary, go) =
                (form.clone(), dest.clone(), summary.clone(), go.clone());
            r.connect_toggled(move |r| {
                if r.is_active() {
                    refresh_form(&form, &dest, &summary, &go);
                }
            });
        }
        f.dests = dests;
        f.radio_anchor = Some(anchor);
    }

    let items = f.items();
    let parts: Vec<u64> = f
        .picks
        .iter()
        .flat_map(|p| p.chosen())
        .map(|v| PlanItem::new(v).max_bytes(v.size))
        .collect();
    let need = model::SpaceNeed::of(&parts);
    let free = f
        .dest()
        .and_then(|d| f.free.get(&d.device).copied().flatten());
    let (title, text, ok) = if items.is_empty() {
        ("Marca algo que copiar".to_string(), String::new(), false)
    } else if f.dest().is_none() {
        ("Falta el destino".to_string(), String::new(), false)
    } else {
        let n = items.len();
        let title = format!(
            "{n} {} · hasta {} de copia y {} temporales para comprobarla",
            if n == 1 { "parte" } else { "partes" },
            human_size(need.copies),
            human_size(need.scratch)
        );
        let have = free.map(human_size).unwrap_or_default();
        let text = match need.fit(free) {
            model::Fit::Fits => format!("Cabe: el destino tiene {have} libres."),
            model::Fit::Tight => format!(
                "Va justo: sin comprimir harían falta hasta {} y el destino tiene {have} \
                 libres. Comprimida suele ocupar menos, pero puede no caber. Para ir sobre \
                 seguro, copia menos partes cada vez.",
                human_size(need.total())
            ),
            model::Fit::No => format!(
                "⚠ No cabe: solo comprobar la parte más grande necesita {} temporales y el \
                 destino tiene {have} libres. Usa un disco con más espacio.",
                human_size(need.scratch)
            ),
            model::Fit::Unknown => {
                "No se ha podido medir el espacio libre del destino; se comprueba al empezar."
                    .into()
            }
        };
        (title, text, true)
    };
    summary.set_title(&title);
    summary.set_subtitle(&text);
    go.set_sensitive(ok);
}

// ---------------------------------------------------------------- progreso

fn progress_page(
    app: &adw::Application,
    nav: &adw::NavigationView,
    items: Vec<PlanItem>,
    disks: Vec<model::PlanDisk>,
    dest: Destination,
) -> adw::NavigationPage {
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header(app));
    let page = adw::NavigationPage::builder()
        .title("Copiando")
        .child(&toolbar)
        .can_pop(false)
        .build();

    let bar = gtk::ProgressBar::builder().show_text(true).build();
    let part = gtk::Label::new(None);
    part.add_css_class("step-title");
    part.set_wrap(true);
    let phase = gtk::Label::new(Some("Preparando…"));
    phase.add_css_class("dim-label");
    // Bytes de la fase en curso y velocidad: «Copiando: 12 GiB de 116 GiB».
    let bytes = gtk::Label::new(None);
    bytes.add_css_class("numeric");
    bytes.set_wrap(true);
    let elapsed = gtk::Label::new(Some("0:00"));
    elapsed.add_css_class("numeric");
    elapsed.add_css_class("dim-label");
    let log = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let scroll = gtk::ScrolledWindow::builder()
        .child(&log)
        .min_content_height(220)
        .build();
    scroll.add_css_class("card");
    let details = gtk::Expander::builder()
        .label("Ver detalles")
        .child(&scroll)
        .margin_top(12)
        .build();
    let col = gtk::Box::new(gtk::Orientation::Vertical, 8);
    col.append(&part);
    col.append(&bar);
    col.append(&phase);
    col.append(&bytes);
    col.append(&elapsed);
    col.append(&details);
    let status = adw::StatusPage::builder()
        .icon_name("document-save-symbolic")
        .title("Copiando y comprobando")
        .description("No apagues el equipo ni desconectes el disco de destino.")
        .child(&adw::Clamp::builder().maximum_size(640).child(&col).build())
        .vexpand(true)
        .build();
    toolbar.set_content(Some(&status));

    let n = items.len();
    // Cada parte pesa lo que hay que leer de ella: la partición entera, o
    // lo usado en un Btrfs (que además sirve de total supuesto del send).
    let mut meter = Meter::new(
        items
            .iter()
            .map(|it| {
                let bytes = it.max_bytes(it.size);
                if it.btrfs {
                    Part::new(bytes, progress::COPY_BTRFS).with_estimate(bytes)
                } else {
                    Part::new(bytes, progress::COPY_RAW)
                }
            })
            .collect(),
    );
    // Tamaño entero de cada parte, por si un Btrfs acaba copiándose sector
    // a sector.
    let sizes: Vec<u64> = items.iter().map(|it| it.size).collect();
    let (tx, rx) = mpsc::channel::<PlanEvent>();
    let results: Rc<RefCell<Vec<Option<PartResult>>>> =
        Rc::new(RefCell::new((0..n).map(|_| None).collect()));
    let tables: Rc<RefCell<Vec<Result<PathBuf, String>>>> = Rc::default();
    let current = Rc::new(Cell::new(0usize));
    let verifying = Rc::new(Cell::new(false));
    let start = Instant::now();
    let titles: Vec<String> = items.iter().map(|i| i.title.clone()).collect();
    {
        let (results, tables, current, verifying) = (
            results.clone(),
            tables.clone(),
            current.clone(),
            verifying.clone(),
        );
        let (bar, part, phase, bytes, elapsed, log, scroll) = (
            bar.clone(),
            part.clone(),
            phase.clone(),
            bytes.clone(),
            elapsed.clone(),
            log.clone(),
            scroll.clone(),
        );
        let (tb, nav, page2) = (toolbar.clone(), nav.clone(), page.clone());
        glib::timeout_add_local(Duration::from_millis(250), move || {
            let buf = log.buffer();
            let mut finished = false;
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    PlanEvent::Part(i) => {
                        current.set(i);
                        verifying.set(false);
                        meter.start(i);
                    }
                    PlanEvent::Command(c) => {
                        if is_verify_command(&c) {
                            verifying.set(true);
                        }
                        buf.insert(&mut buf.end_iter(), &progress::log_line(&c));
                        let adj = scroll.vadjustment();
                        adj.set_value(adj.upper());
                    }
                    PlanEvent::Bytes(p) => meter.on(p, Instant::now()),
                    PlanEvent::SectorBySector(i) => {
                        if let Some(&size) = sizes.get(i) {
                            meter.set_part(i, Part::new(size, progress::COPY_RAW));
                        }
                    }
                    PlanEvent::Done(i, r) => {
                        results.borrow_mut()[i] = Some(*r);
                        meter.done(i);
                    }
                    PlanEvent::Table(r) => tables.borrow_mut().push(r),
                    // Un conjunto que no se pudo escribir se enseña con las tablas.
                    PlanEvent::Set(Ok(_)) => {}
                    PlanEvent::Set(Err(e)) => tables.borrow_mut().push(Err(format!(
                        "no se pudo escribir el conjunto de copia: {e}"
                    ))),
                    PlanEvent::Finished => finished = true,
                }
            }
            let i = current.get();
            if finished {
                meter.finish();
            }
            // Por bytes: cada parte pesa lo que ocupa y avanza con lo que
            // el motor va leyendo y escribiendo.
            let frac = meter.fraction();
            bar.set_fraction(frac);
            bar.set_text(Some(&progress::bar_text(
                frac,
                meter.remaining(start.elapsed()),
            )));
            part.set_text(&format!(
                "Parte {} de {n} · {}",
                (i + 1).min(n),
                titles.get(i).map(String::as_str).unwrap_or("")
            ));
            phase.set_text(if verifying.get() || meter.checking() {
                "Comprobando la copia: se restaura aparte y se compara con el original…"
            } else {
                "Copiando…"
            });
            bytes.set_text(&meter.detail().unwrap_or_default());
            let secs = start.elapsed().as_secs();
            elapsed.set_text(&format!(
                "{}:{:02}:{:02}",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            ));
            if finished {
                let r: Vec<_> = results.borrow_mut().drain(..).flatten().collect();
                tb.set_content(Some(&summary_view(&nav, &titles, r, &tables.borrow())));
                page2.set_can_pop(true);
                page2.set_title("Resultado");
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }
    gio::spawn_blocking(move || model::run_plan(&items, &disks, &dest, tx));
    page
}

/// La copia ha terminado y empieza la comprobación (restaurar aparte).
fn is_verify_command(c: &str) -> bool {
    c.starts_with("btrfs receive") || c.starts_with("losetup") || c.starts_with("mkfs")
}

// --------------------------------------------------------------- resultado

fn summary_view(
    nav: &adw::NavigationView,
    titles: &[String],
    results: Vec<PartResult>,
    tables: &[Result<PathBuf, String>],
) -> gtk::Widget {
    let results: Vec<Result<(Rc<Report>, PathBuf), String>> = results
        .into_iter()
        .map(|r| r.map(|(rep, p)| (Rc::new(rep), p)))
        .collect();
    let page = adw::PreferencesPage::new();
    // 0 válida, 1 sin verificar del todo, 2 no vale.
    let level = |r: &Result<(Rc<Report>, PathBuf), String>| match r {
        Ok((rep, _)) if rep.error.is_none() => match rep.verdict() {
            Verdict::Valid => 0,
            Verdict::Reduced => 1,
            Verdict::Invalid => 2,
        },
        _ => 2,
    };
    let worst = results.iter().map(level).max().unwrap_or(2);
    let (icon, title, desc, css) = match worst {
        0 => (
            "object-select-symbolic",
            "Copia comprobada",
            "Se ha restaurado aparte y coincide con el original: se puede restaurar.",
            "success",
        ),
        1 => (
            "dialog-warning-symbolic",
            "Copia hecha, pero sin comprobar del todo",
            "No falló nada, pero algún paso de la comprobación no se pudo hacer. Mira \
             abajo cuál antes de fiarte.",
            "warning",
        ),
        _ => (
            "dialog-error-symbolic",
            "Esta copia NO vale",
            "Alguna parte falló o no pasó la comprobación. No confíes en ella.",
            "error",
        ),
    };
    let head = adw::StatusPage::builder()
        .icon_name(icon)
        .title(title)
        .description(desc)
        .build();
    head.add_css_class(css);
    head.add_css_class("compact");
    let hg = adw::PreferencesGroup::new();
    hg.add(&head);
    page.add(&hg);

    let parts = group(
        "Partes",
        Some("Pulsa una para ver la comprobación paso a paso."),
    );
    for (t, r) in titles.iter().zip(&results) {
        let (word, class, icon) = match level(r) {
            0 => ("Comprobada", "verdict-ok", "object-select-symbolic"),
            1 => (
                "Sin comprobar del todo",
                "verdict-warn",
                "dialog-warning-symbolic",
            ),
            _ => ("No vale", "verdict-bad", "dialog-error-symbolic"),
        };
        let detail = match r {
            Ok(_) => word.to_string(),
            Err(e) => format!("{word}: {e}"),
        };
        let row = plain_row(t, &detail);
        let img = gtk::Image::from_icon_name(icon);
        img.add_css_class(class);
        row.add_prefix(&img);
        if let Ok((report, path)) = r {
            row.set_activatable(true);
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let (nav, report, path) = (nav.clone(), report.clone(), path.clone());
            row.connect_activated(move |_| {
                let tb = adw::ToolbarView::new();
                tb.add_top_bar(&adw::HeaderBar::new());
                tb.set_content(Some(&result_view(&nav, &report, &path)));
                nav.push(
                    &adw::NavigationPage::builder()
                        .title("Detalle")
                        .child(&tb)
                        .build(),
                );
            });
        }
        parts.add(&row);
    }
    page.add(&parts);

    if !tables.is_empty() {
        let tg = group("Tabla de particiones", None);
        for t in tables {
            tg.add(&match t {
                Ok(p) => plain_row("Guardada", &p.display().to_string()),
                Err(e) => plain_row("No se pudo guardar", e),
            });
        }
        page.add(&tg);
    }

    let back = gtk::Button::builder()
        .label("Volver al inicio")
        .halign(gtk::Align::Center)
        .build();
    back.add_css_class("pill");
    {
        let nav = nav.clone();
        back.connect_clicked(move |_| {
            nav.pop_to_tag("inicio");
        });
    }
    let g = adw::PreferencesGroup::new();
    g.add(&back);
    page.add(&g);
    page.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(label: &str) -> &'static Tool {
        TOOLS
            .iter()
            .flat_map(|(_, tools)| tools.iter())
            .find(|t| t.label.starts_with(label))
            .unwrap()
    }

    #[test]
    fn tools_menu_has_partitions_and_data_recovery() {
        let sections: Vec<&str> = TOOLS.iter().map(|(s, _)| *s).collect();
        assert_eq!(sections, ["Particiones", "Recuperar datos"]);
        let programs: Vec<&str> = TOOLS
            .iter()
            .flat_map(|(_, tools)| tools.iter())
            .map(|t| t.program)
            .collect();
        assert_eq!(programs, ["gparted", "testdisk", "photorec", "ddrescue"]);
    }

    #[test]
    fn console_tools_open_in_a_terminal_and_missing_ones_are_off() {
        let all = |p: &str| Some(PathBuf::from("/usr/bin").join(p));
        let (program, args) = tool_command(tool("GParted"), &all).unwrap();
        assert_eq!(program, PathBuf::from("/usr/bin/gparted"));
        assert!(args.is_empty());
        let (program, args) = tool_command(tool("TestDisk"), &all).unwrap();
        assert_eq!(program, PathBuf::from("/usr/bin/foot"));
        assert_eq!(args, [FOOT_FONT, "-e", "/usr/bin/testdisk"]);
        let (program, args) = tool_command(tool("ddrescue"), &all).unwrap();
        assert_eq!(program, PathBuf::from("/usr/bin/foot"));
        assert_eq!(args[1], "-e");
        assert!(args.len() >= 3);
        // Otra terminal no recibe opciones de foot.
        let xterm = |p: &str| (p != "foot").then(|| PathBuf::from("/usr/bin").join(p));
        let (program, args) = tool_command(tool("PhotoRec"), &xterm).unwrap();
        assert_eq!(program, PathBuf::from("/usr/bin/xterm"));
        assert_eq!(args, ["-e", "/usr/bin/photorec"]);

        // Sin terminal, las de consola no se ofrecen; GParted sí.
        let no_terminal = |p: &str| (!TERMINALS.contains(&p)).then(|| PathBuf::from(p));
        assert!(tool_command(tool("PhotoRec"), &no_terminal).is_none());
        assert!(tool_command(tool("GParted"), &no_terminal).is_some());
        // Sin el programa, tampoco.
        let nothing = |_: &str| None;
        assert!(tool_command(tool("GParted"), &nothing).is_none());
    }

    #[test]
    fn programs_are_found_in_sbin_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mitool"), "").unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            find_program_in("mitool", Some(&path)),
            Some(dir.path().join("mitool"))
        );
        assert_eq!(find_program_in("no-existe-partshield", Some(&path)), None);
        assert_eq!(find_program_in("no-existe-partshield", None), None);
    }
}

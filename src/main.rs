//! Интерфейс OxidiZip на GTK4 без libadwaita.

mod dialogs;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use gtk4 as gtk;
use oxidizip::*;

#[derive(Clone)]
struct Row {
    path: PathBuf,
    name: String,
    is_dir: bool,
    size: u64,
    modified: String,
    encrypted: bool,
}

#[derive(Default)]
struct State {
    archive: Option<Arc<Archive>>,
    /// Текущая папка внутри архива.
    cwd: PathBuf,
    password: Option<String>,
    codepage: Option<u32>,
    job: Option<Ctx>,
    /// Ещё не обработанные архивы для «Распаковать сюда».
    queue: Vec<PathBuf>,
}

struct App {
    window: gtk::ApplicationWindow,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    location: gtk::Label,
    status: gtk::Label,
    search: gtk::SearchEntry,
    progress: gtk::ProgressBar,
    cancel: gtk::Button,
    up: gtk::Button,
    /// Кнопки, требующие открытого архива.
    needs_archive: Vec<gtk::Button>,
    needs_writable: Vec<gtk::Button>,
    /// Недоступно, пока идёт операция.
    always: Vec<gtk::Widget>,
    /// Извлечённые для просмотра файлы живут, пока открыто окно.
    previews: RefCell<Vec<tempfile::TempDir>>,
    state: RefCell<State>,
}

type Ui = Rc<App>;

/// Внутренний флаг: архив лежит во временной папке просмотра, удалить её при выходе.
const OWNED_TEMP: &str = "--owned-temp";
const VIEW_PREFIX: &str = "oxidizip-view-";

/// Удалять разрешено только нашу папку просмотра прямо во временном каталоге.
fn owned_temp_dir(file: &Path) -> Option<PathBuf> {
    let dir = file.parent()?;
    let ours = dir.parent() == Some(std::env::temp_dir().as_path())
        && dir.file_name()?.to_str()?.starts_with(VIEW_PREFIX);
    ours.then(|| dir.to_path_buf())
}

fn main() -> glib::ExitCode {
    let mut args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let mut owned: Option<(PathBuf, PathBuf)> = None;
    if args.first().is_some_and(|a| a == OWNED_TEMP) {
        args.remove(0);
        owned = args.first().and_then(|file| Some((file.clone(), owned_temp_dir(file)?)));
    }
    if args.first().is_some_and(|a| a == "--help" || a == "-h") {
        println!(
            "oxidizip [АРХИВ]\n\
             oxidizip --extract-here АРХИВ...\n\
             oxidizip --extract-to АРХИВ\n\
             oxidizip --add ФАЙЛ..."
        );
        return glib::ExitCode::SUCCESS;
    }
    let app = gtk::Application::builder()
        .application_id("io.github.oxidizip")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        let ui = build(app);
        ui.window.present();
        ui.window.child_focus(gtk::DirectionType::TabForward);
        command_line(&ui, &args);
    });
    let code = app.run_with_args::<&str>(&[]);
    if let Some((file, dir)) = owned {
        // Только свой файл и пустую папку: то, что пользователь положил рядом, остаётся.
        let _ = std::fs::remove_file(file);
        let _ = std::fs::remove_dir(dir);
    }
    code
}

fn command_line(ui: &Ui, args: &[PathBuf]) {
    let absolute = |p: &PathBuf| std::path::absolute(p).unwrap_or_else(|_| p.clone());
    let rest: Vec<PathBuf> = args.iter().skip(1).map(absolute).collect();
    match args.first().and_then(|a| a.to_str()) {
        Some("--add") if !rest.is_empty() => dialogs::create(ui, rest),
        Some("--extract-to") if !rest.is_empty() => {
            open(ui, rest[0].clone(), None, |ui| ask_destination(ui, Vec::new()))
        }
        Some("--extract-here") if !rest.is_empty() => extract_here(ui, rest),
        // Флаг без файлов — просто открыть окно.
        Some("--add" | "--extract-to" | "--extract-here") => {}
        _ => {
            if let Some(first) = args.first() {
                open(ui, absolute(first), None, |_| {});
            }
        }
    }
}

fn button(label: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder().label(label).tooltip_text(tooltip).build()
}

fn build(app: &gtk::Application) -> Ui {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("OxidiZip")
        .default_width(900)
        .default_height(600)
        .build();

    let header = gtk::HeaderBar::new();
    let open_btn = button("Открыть", "Открыть архив (Ctrl+O)");
    let create_btn = button("Создать", "Создать новый архив (Ctrl+N)");
    let add_btn = button("Добавить", "Добавить файлы в корень архива");
    let delete_btn = button("Удалить", "Удалить выбранное из архива (Delete)");
    let extract_btn = button("Распаковать", "Распаковать выбранное или всё (Ctrl+E)");
    let test_btn = button("Проверить", "Проверить целостность архива");
    extract_btn.add_css_class("suggested-action");
    for b in [&open_btn, &create_btn, &add_btn, &delete_btn] {
        header.pack_start(b);
    }
    header.pack_end(&extract_btn);
    header.pack_end(&test_btn);
    window.set_titlebar(Some(&header));

    let up = button("↑ Вверх", "На уровень выше (Backspace)");
    let location = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::Start)
        .build();
    let search = gtk::SearchEntry::builder().placeholder_text("Поиск в архиве").build();
    let encoding = gtk::DropDown::from_strings(&["Имена: авто", "Имена: CP866", "Имена: CP1251"]);
    encoding.set_tooltip_text(Some("Кодировка имён в старых zip-архивах"));
    let path_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for w in [up.upcast_ref::<gtk::Widget>(), location.upcast_ref(), search.upcast_ref()] {
        path_bar.append(w);
    }
    path_bar.append(&encoding);

    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let view = gtk::ColumnView::new(None::<gtk::MultiSelection>);
    let sorted = gtk::SortListModel::new(Some(store.clone()), view.sorter());
    let selection = gtk::MultiSelection::new(Some(sorted));
    view.set_model(Some(&selection));
    view.set_show_column_separators(true);
    view.set_enable_rubberband(true);
    view.append_column(&column("Имя", 0.0, true, name_text, |a, b| {
        (!a.is_dir, a.name.to_lowercase()).cmp(&(!b.is_dir, b.name.to_lowercase()))
    }));
    view.append_column(&column(
        "Размер",
        1.0,
        false,
        |r| if r.is_dir { String::new() } else { human_size(r.size) },
        |a, b| a.size.cmp(&b.size),
    ));
    view.append_column(&column("Изменён", 0.0, false, |r| r.modified.clone(), |a, b| {
        a.modified.cmp(&b.modified)
    }));
    let scroll = gtk::ScrolledWindow::builder().child(&view).vexpand(true).build();

    let status = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .label("Откройте архив или перетащите файлы в окно")
        .build();
    let progress = gtk::ProgressBar::builder().valign(gtk::Align::Center).visible(false).build();
    let cancel = button("Отмена", "Прервать операцию");
    cancel.set_visible(false);
    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bottom.append(&status);
    bottom.append(&progress);
    bottom.append(&cancel);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    for side in [&path_bar, &bottom] {
        side.set_margin_start(8);
        side.set_margin_end(8);
    }
    path_bar.set_margin_top(6);
    bottom.set_margin_bottom(6);
    root.append(&path_bar);
    root.append(&scroll);
    root.append(&bottom);
    window.set_child(Some(&root));

    let ui: Ui = Rc::new(App {
        window,
        store,
        selection,
        location,
        status,
        search,
        progress,
        cancel,
        up,
        needs_archive: vec![extract_btn.clone(), test_btn.clone()],
        needs_writable: vec![add_btn.clone(), delete_btn.clone()],
        always: vec![
            open_btn.clone().upcast(),
            create_btn.clone().upcast(),
            encoding.clone().upcast(),
        ],
        previews: RefCell::default(),
        state: RefCell::default(),
    });
    update_buttons(&ui);
    view.grab_focus();

    macro_rules! on {
        ($widget:expr, $signal:ident, $ui:ident => $body:expr) => {{
            let weak = Rc::downgrade(&ui);
            $widget.$signal(move |_| {
                if let Some($ui) = weak.upgrade() {
                    $body;
                }
            });
        }};
    }
    on!(open_btn, connect_clicked, ui => choose_archive(&ui));
    on!(create_btn, connect_clicked, ui => choose_inputs(&ui, dialogs::create));
    on!(add_btn, connect_clicked, ui => choose_inputs(&ui, add_files));
    on!(delete_btn, connect_clicked, ui => delete_selected(&ui));
    on!(extract_btn, connect_clicked, ui => ask_destination(&ui, selected_paths(&ui)));
    on!(test_btn, connect_clicked, ui => test_archive(&ui));
    on!(ui.up, connect_clicked, ui => go_up(&ui));
    on!(ui.search, connect_search_changed, ui => refresh(&ui));
    on!(ui.cancel, connect_clicked, ui => {
        ui.state.borrow_mut().queue.clear();
        if let Some(job) = &ui.state.borrow().job {
            job.cancel();
        }
    });
    let weak = Rc::downgrade(&ui);
    encoding.connect_selected_notify(move |list| {
        if let Some(ui) = weak.upgrade() {
            ui.state.borrow_mut().codepage = [None, Some(866), Some(1251)][list.selected() as usize];
            reload(&ui);
        }
    });

    let weak = Rc::downgrade(&ui);
    view.connect_activate(move |_, position| {
        if let Some(ui) = weak.upgrade() {
            activate_row(&ui, position);
        }
    });

    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let weak = Rc::downgrade(&ui);
    drop.connect_drop(move |_, value, _, _| {
        let (Some(ui), Ok(list)) = (weak.upgrade(), value.get::<gdk::FileList>()) else {
            return false;
        };
        let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
        dropped(&ui, paths);
        true
    });
    ui.window.add_controller(drop);

    let keys = gtk::EventControllerKey::new();
    let weak = Rc::downgrade(&ui);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let Some(ui) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if ui.state.borrow().job.is_some() {
            return glib::Propagation::Proceed;
        }
        let ctrl = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
        let typing = gtk::prelude::GtkWindowExt::focus(&ui.window)
            .is_some_and(|f| f.is::<gtk::Text>());
        match key {
            gdk::Key::o if ctrl => choose_archive(&ui),
            gdk::Key::n if ctrl => choose_inputs(&ui, dialogs::create),
            gdk::Key::e if ctrl => ask_destination(&ui, selected_paths(&ui)),
            gdk::Key::BackSpace if !typing => go_up(&ui),
            gdk::Key::Delete if !typing => delete_selected(&ui),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    ui.window.add_controller(keys);

    // Окно держит App живым.
    let keep = ui.clone();
    ui.window.connect_close_request(move |_| {
        keep.state.borrow_mut().queue.clear();
        if let Some(job) = &keep.state.borrow().job {
            // Сначала остановить архиватор, иначе он переживёт окно.
            job.cancel();
            return glib::Propagation::Stop;
        }
        keep.previews.borrow_mut().clear();
        glib::Propagation::Proceed
    });
    ui
}

fn name_text(row: &Row) -> String {
    let mark = if row.is_dir { "📁" } else if row.encrypted { "🔒" } else { "📄" };
    format!("{mark} {}", row.name)
}

fn column(
    title: &str,
    xalign: f32,
    expand: bool,
    text: fn(&Row) -> String,
    compare: fn(&Row, &Row) -> std::cmp::Ordering,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let label = gtk::Label::builder()
            .xalign(xalign)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        item.downcast_ref::<gtk::ListItem>().expect("ListItem").set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        let row = item.item().and_downcast::<glib::BoxedAnyObject>().expect("row");
        let label = item.child().and_downcast::<gtk::Label>().expect("label");
        label.set_label(&text(&row.borrow::<Row>()));
    });
    let sorter = gtk::CustomSorter::new(move |a, b| {
        let a = a.downcast_ref::<glib::BoxedAnyObject>().expect("row");
        let b = b.downcast_ref::<glib::BoxedAnyObject>().expect("row");
        compare(&a.borrow::<Row>(), &b.borrow::<Row>()).into()
    });
    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_sorter(Some(&sorter));
    column.set_expand(expand);
    column.set_resizable(true);
    column
}

/// Содержимое папки `cwd`; при поиске — совпадения по всему архиву.
fn rows(entries: &[Entry], cwd: &Path, query: &str) -> Vec<Row> {
    let row = |path: &Path, name: String, entry: &Entry, is_dir: bool| Row {
        path: path.to_path_buf(),
        name,
        is_dir,
        size: if is_dir { 0 } else { entry.size },
        modified: entry.modified.clone(),
        encrypted: entry.encrypted,
    };
    if !query.is_empty() {
        let query = query.to_lowercase();
        return entries
            .iter()
            .filter(|e| {
                e.path.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains(&query))
            })
            .take(5000)
            .map(|e| row(&e.path, e.path.display().to_string(), e, e.is_dir))
            .collect();
    }
    let mut found: BTreeMap<PathBuf, Row> = BTreeMap::new();
    for entry in entries {
        let Ok(rest) = entry.path.strip_prefix(cwd) else {
            continue;
        };
        let mut parts = rest.components();
        let Some(first) = parts.next() else {
            continue;
        };
        let nested = parts.next().is_some();
        let path = cwd.join(first);
        let name = first.as_os_str().to_string_lossy().into_owned();
        if nested {
            // Папка, которой может не быть в оглавлении.
            found.entry(path.clone()).or_insert_with(|| Row {
                path,
                name,
                is_dir: true,
                size: 0,
                modified: String::new(),
                encrypted: false,
            });
        } else {
            found.insert(path.clone(), row(&path, name, entry, entry.is_dir));
        }
    }
    found.into_values().collect()
}

fn refresh(ui: &Ui) {
    let state = ui.state.borrow();
    ui.store.remove_all();
    let Some(archive) = &state.archive else {
        ui.location.set_label("");
        return;
    };
    let items: Vec<glib::BoxedAnyObject> = rows(&archive.entries, &state.cwd, &ui.search.text())
        .into_iter()
        .map(glib::BoxedAnyObject::new)
        .collect();
    ui.store.extend_from_slice(&items);
    let name = archive.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    ui.location.set_label(&format!("{name}: /{}", state.cwd.display()));
    ui.window.set_title(Some(&format!("{name} — OxidiZip")));
}

fn update_buttons(ui: &Ui) {
    let state = ui.state.borrow();
    let busy = state.job.is_some();
    let open = state.archive.is_some() && !busy;
    let writable = open && state.archive.as_ref().is_some_and(|a| a.writable());
    ui.needs_archive.iter().for_each(|b| b.set_sensitive(open));
    ui.needs_writable.iter().for_each(|b| b.set_sensitive(writable));
    ui.always.iter().for_each(|b| b.set_sensitive(!busy));
    ui.up.set_sensitive(!state.cwd.as_os_str().is_empty());
    ui.progress.set_visible(busy);
    ui.cancel.set_visible(busy);
}

/// Выполнить долгую операцию в отдельном потоке.
fn run_job<T: Send + 'static>(
    ui: &Ui,
    title: &str,
    job: impl FnOnce(&Ctx) -> Result<T> + Send + 'static,
    done: impl FnOnce(&Ui, Result<T>) + 'static,
) {
    let ctx = Ctx::default();
    {
        let mut state = ui.state.borrow_mut();
        if state.job.is_some() {
            return;
        }
        state.job = Some(ctx.clone());
    }
    ui.status.set_label(title);
    ui.progress.set_fraction(0.0);
    update_buttons(ui);

    let (bar, watched) = (ui.progress.clone(), ctx.clone());
    let ticker = glib::timeout_add_local(Duration::from_millis(100), move || {
        match watched.percent() {
            0 => bar.pulse(),
            p => bar.set_fraction(f64::from(p) / 100.0),
        }
        glib::ControlFlow::Continue
    });
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || job(&ctx))
            .await
            .unwrap_or_else(|_| Err(Error::Failed("внутренняя ошибка".into())));
        ticker.remove();
        ui.state.borrow_mut().job = None;
        ui.status.set_label("Готово");
        update_buttons(&ui);
        done(&ui, result);
    });
}

fn report(ui: &Ui, error: Error) {
    if matches!(error, Error::Cancelled) {
        ui.status.set_label("Отменено");
    } else {
        ui.status.set_label("Ошибка");
        dialogs::message(ui, "Не получилось", &error.to_string());
    }
}

fn options(ui: &Ui) -> Options {
    let state = ui.state.borrow();
    Options { password: state.password.clone(), codepage: state.codepage }
}

fn current(ui: &Ui) -> Option<Arc<Archive>> {
    ui.state.borrow().archive.clone()
}

/// Открыть архив, при необходимости спросив пароль.
fn open(ui: &Ui, path: PathBuf, password: Option<String>, then: impl FnOnce(&Ui) + 'static) {
    let opts = Options { password: password.clone(), codepage: ui.state.borrow().codepage };
    let target = path.clone();
    run_job(
        ui,
        "Читаю оглавление…",
        move |ctx| Archive::open(&target, &opts, ctx),
        move |ui, result| match result {
            Ok(archive) => {
                ui.status.set_label(&format!("Элементов: {}", archive.entries.len()));
                {
                    let mut state = ui.state.borrow_mut();
                    state.archive = Some(Arc::new(archive));
                    state.password = password;
                    state.cwd = PathBuf::new();
                }
                ui.search.set_text("");
                refresh(ui);
                update_buttons(ui);
                then(ui);
            }
            Err(e @ (Error::NeedPassword | Error::WrongPassword)) => {
                let title = e.to_string();
                dialogs::password(ui, &title, move |ui, p| open(ui, path, Some(p), then));
            }
            Err(e) => report(ui, e),
        },
    );
}

fn reload(ui: &Ui) {
    if let Some(archive) = current(ui) {
        let password = ui.state.borrow().password.clone();
        open(ui, archive.path.clone(), password, |_| {});
    }
}

/// Выполнить операцию над архивом; если нужен пароль — спросить и повторить.
fn with_password(
    ui: &Ui,
    title: &'static str,
    job: impl Fn(&Options, &Ctx) -> Result<Vec<String>> + Clone + Send + 'static,
    done: impl FnOnce(&Ui, Vec<String>) + 'static,
) {
    let opts = options(ui);
    let again = job.clone();
    run_job(ui, title, move |ctx| job(&opts, ctx), move |ui, result| match result {
        Ok(warnings) => done(ui, warnings),
        Err(e @ (Error::NeedPassword | Error::WrongPassword)) => {
            ui.state.borrow_mut().password = None;
            dialogs::password(ui, &e.to_string(), move |ui, p| {
                ui.state.borrow_mut().password = Some(p);
                with_password(ui, title, again, done);
            });
        }
        Err(e) => report(ui, e),
    });
}

/// Спросить пароль заранее, если данные зашифрованы: у zip оглавление открыто.
fn ensure_password(ui: &Ui, then: impl FnOnce(&Ui) + 'static) {
    let needed = current(ui).is_some_and(|a| a.encrypted()) && ui.state.borrow().password.is_none();
    if needed {
        dialogs::password(ui, "Архив зашифрован", move |ui, p| {
            ui.state.borrow_mut().password = Some(p);
            then(ui);
        });
    } else {
        then(ui);
    }
}

fn selected_paths(ui: &Ui) -> Vec<PathBuf> {
    let set = ui.selection.selection();
    (0..set.size())
        .filter_map(|i| ui.selection.item(set.nth(i as u32)))
        .filter_map(|o| o.downcast::<glib::BoxedAnyObject>().ok())
        .map(|o| o.borrow::<Row>().path.clone())
        .collect()
}

fn go_up(ui: &Ui) {
    ui.state.borrow_mut().cwd.pop();
    refresh(ui);
    update_buttons(ui);
}

fn activate_row(ui: &Ui, position: u32) {
    if ui.state.borrow().job.is_some() {
        return;
    }
    let Some(row) = ui.selection.item(position).and_downcast::<glib::BoxedAnyObject>() else {
        return;
    };
    let row = row.borrow::<Row>().clone();
    if row.is_dir {
        ui.state.borrow_mut().cwd = row.path;
        ui.search.set_text("");
        refresh(ui);
        update_buttons(ui);
    } else {
        ensure_password(ui, move |ui| preview(ui, row.path));
    }
}

/// Извлечь один файл во временную папку и открыть.
fn preview(ui: &Ui, path: PathBuf) {
    let Some(archive) = current(ui) else { return };
    let temp = match tempfile::Builder::new().prefix(VIEW_PREFIX).tempdir() {
        Ok(t) => t,
        Err(e) => return report(ui, e.into()),
    };
    let dest = temp.path().to_path_buf();
    let file = dest.join(path.file_name().unwrap_or_default());
    with_password(
        ui,
        "Извлекаю файл…",
        move |opts, ctx| {
            archive.extract(std::slice::from_ref(&path), &dest, Conflict::Overwrite, opts, ctx)
        },
        move |ui, warnings| {
            if !std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
                return dialogs::message(ui, "Нечего открыть", &warnings.join("\n"));
            }
            open_extracted(ui, file, temp);
        },
    );
}

fn is_archive_name(path: &Path) -> bool {
    const EXT: [&str; 22] = [
        "7z", "zip", "rar", "tar", "gz", "tgz", "bz2", "xz", "txz", "zst", "lz4", "iso", "cab",
        "deb", "rpm", "cpio", "wim", "jar", "apk", "cbz", "cbr", "001",
    ];
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXT.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn open_extracted(ui: &Ui, file: PathBuf, temp: tempfile::TempDir) {
    // Только чтение: правки во временной копии пропали бы незаметно.
    let readonly = std::os::unix::fs::PermissionsExt::from_mode(0o400);
    if let Err(e) = std::fs::set_permissions(&file, readonly) {
        return report(ui, e.into());
    }
    if is_archive_name(&file) {
        // Вложенный архив открываем в новом окне.
        // Временную папку удалит дочернее окно: оно может пережить это.
        let dir = temp.keep();
        let child = std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe).arg(OWNED_TEMP).arg(&file).spawn()
        });
        match child {
            Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
            Err(e) => {
                let _ = std::fs::remove_dir_all(dir);
                report(ui, e.into());
            }
        }
        return;
    }
    ui.previews.borrow_mut().push(temp);
    // Файлы из архива — недоверенные: программы и ярлыки запускаем не молча.
    let (kind, _) = gio::content_type_guess(Some(&file), None::<&[u8]>);
    let risky = ["executable", "desktop", "script", "shellscript", "msdownload", "java-archive"]
        .iter()
        .any(|k| kind.contains(k));
    let launch = move |ui: &Ui| {
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&file)));
        launcher.launch(Some(&ui.window), None::<&gio::Cancellable>, |_| {});
    };
    if risky {
        dialogs::confirm(
            ui,
            "Открыть файл из архива?",
            "Это программа или скрипт. Открывайте, только если доверяете архиву.",
            "Открыть",
            launch,
        );
    } else {
        launch(ui);
    }
}

fn choose_archive(ui: &Ui) {
    let ui = ui.clone();
    let dialog = gtk::FileDialog::builder().title("Открыть архив").modal(true).build();
    dialog.open(Some(&ui.window.clone()), None::<&gio::Cancellable>, move |result| {
        if let Some(path) = result.ok().and_then(|f| f.path()) {
            open(&ui, path, None, |_| {});
        }
    });
}

fn choose_inputs(ui: &Ui, then: fn(&Ui, Vec<PathBuf>)) {
    dialogs::files_or_folders(ui, then);
}

fn dropped(ui: &Ui, paths: Vec<PathBuf>) {
    if paths.is_empty() || ui.state.borrow().job.is_some() {
        return;
    }
    if paths.len() == 1 && paths[0].is_file() && is_archive_name(&paths[0]) {
        open(ui, paths[0].clone(), None, |_| {});
    } else if current(ui).is_some_and(|a| a.writable()) {
        let question = format!("Добавить элементов: {} в открытый архив?", paths.len());
        dialogs::confirm(ui, "Добавить в архив", &question, "Добавить", move |ui| {
            add_files(ui, paths)
        });
    } else {
        dialogs::create(ui, paths);
    }
}

fn add_files(ui: &Ui, paths: Vec<PathBuf>) {
    let Some(archive) = current(ui) else { return };
    let inputs = paths.clone();
    run_job(
        ui,
        "Сравниваю с архивом…",
        move |ctx| archive.replaced_by(&inputs, ctx),
        move |ui, result| match result {
            Ok(replaced) if replaced.is_empty() => add_now(ui, paths),
            Ok(replaced) => {
                let list: Vec<String> =
                    replaced.iter().take(10).map(|p| p.display().to_string()).collect();
                let question =
                    format!("Будет заменено файлов: {}.\n{}", replaced.len(), list.join("\n"));
                dialogs::confirm(ui, "Заменить в архиве?", &question, "Заменить", move |ui| {
                    add_now(ui, paths)
                });
            }
            Err(e) => report(ui, e),
        },
    );
}

fn add_now(ui: &Ui, paths: Vec<PathBuf>) {
    ensure_password(ui, move |ui| {
        let Some(archive) = current(ui) else { return };
        with_password(
            ui,
            "Добавляю…",
            move |opts, ctx| archive.add(&paths, opts, ctx).map(|()| Vec::new()),
            |ui, _| reload(ui),
        );
    });
}

fn delete_selected(ui: &Ui) {
    let paths = selected_paths(ui);
    if paths.is_empty() || !current(ui).is_some_and(|a| a.writable()) {
        return;
    }
    let question = format!("Удалить из архива элементов: {}? Отменить это нельзя.", paths.len());
    dialogs::confirm(ui, "Удаление", &question, "Удалить", move |ui| {
        ensure_password(ui, move |ui| {
            let Some(archive) = current(ui) else { return };
            with_password(
                ui,
                "Удаляю…",
                move |opts, ctx| archive.delete(&paths, opts, ctx).map(|()| Vec::new()),
                |ui, _| reload(ui),
            );
        });
    });
}

fn test_archive(ui: &Ui) {
    ensure_password(ui, |ui| {
        let Some(archive) = current(ui) else { return };
        with_password(
            ui,
            "Проверяю…",
            move |opts, ctx| archive.test(opts, ctx).map(|()| Vec::new()),
            |ui, _| dialogs::message(ui, "Проверка", "Ошибок не найдено"),
        );
    });
}

fn ask_destination(ui: &Ui, selection: Vec<PathBuf>) {
    let Some(archive) = current(ui) else { return };
    let dialog = gtk::FileDialog::builder().title("Куда распаковать").modal(true).build();
    // Для вложенного архива не предлагаем его временную папку.
    if owned_temp_dir(&archive.path).is_none()
        && let Some(parent) = archive.path.parent()
    {
        dialog.set_initial_folder(Some(&gio::File::for_path(parent)));
    }
    let ui = ui.clone();
    dialog.select_folder(Some(&ui.window.clone()), None::<&gio::Cancellable>, move |result| {
        let Some(dest) = result.ok().and_then(|f| f.path()) else { return };
        let (checked, chosen, target) = (archive.clone(), selection.clone(), dest.clone());
        run_job(
            &ui,
            "Проверяю папку назначения…",
            move |_| Ok(checked.clashes(&chosen, &target)),
            move |ui, result| match result {
                Ok(clash) => ensure_password(ui, move |ui| {
                    if clash {
                        dialogs::conflict(ui, move |ui, c| extract(ui, selection, dest, c));
                    } else {
                        extract(ui, selection, dest, Conflict::Rename);
                    }
                }),
                Err(e) => report(ui, e),
            },
        );
    });
}

fn extract(ui: &Ui, selection: Vec<PathBuf>, dest: PathBuf, conflict: Conflict) {
    let Some(archive) = current(ui) else { return };
    let shown = dest.display().to_string();
    with_password(
        ui,
        "Распаковываю…",
        move |opts, ctx| archive.extract(&selection, &dest, conflict, opts, ctx),
        move |ui, warnings| {
            ui.status.set_label(&format!("Распаковано в {shown}"));
            if !warnings.is_empty() {
                dialogs::message(ui, "Распаковано с предупреждениями", &warnings.join("\n"));
            }
        },
    );
}

/// Запускает следующий архив, когда вся цепочка текущего освобождена:
/// после успеха, ошибки или закрытого диалога пароля.
struct Next(std::rc::Weak<App>);

impl Drop for Next {
    fn drop(&mut self) {
        let ui = self.0.clone();
        glib::timeout_add_local(Duration::from_millis(50), move || {
            let Some(ui) = ui.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // Пока идёт другая операция, очередь не расходуем.
            if ui.state.borrow().job.is_some() {
                return glib::ControlFlow::Continue;
            }
            extract_next(&ui);
            glib::ControlFlow::Break
        });
    }
}

/// «Распаковать сюда» для файлового менеджера: архивы по очереди.
fn extract_here(ui: &Ui, queue: Vec<PathBuf>) {
    ui.state.borrow_mut().queue = queue;
    extract_next(ui);
}

fn extract_next(ui: &Ui) {
    let path = {
        let mut state = ui.state.borrow_mut();
        if state.queue.is_empty() {
            return;
        }
        state.queue.remove(0)
    };
    let next = Next(Rc::downgrade(ui));
    open(ui, path, None, move |ui| {
        ensure_password(ui, move |ui| {
            let Some(archive) = current(ui) else { return };
            let dest = here_dir(&archive);
            let shown = dest.display().to_string();
            with_password(
                ui,
                "Распаковываю…",
                move |opts, ctx| archive.extract(&[], &dest, Conflict::Rename, opts, ctx),
                move |ui, warnings| {
                    ui.status.set_label(&format!("Распаковано в {shown}"));
                    if !warnings.is_empty() {
                        dialogs::message(ui, "Предупреждения", &warnings.join("\n"));
                    }
                    drop(next);
                },
            );
        });
    });
}

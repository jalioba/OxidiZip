//! Диалоги.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gio, glib};
use oxidizip::{Conflict, Format};

use crate::{Ui, open, run_job, report};

pub fn message(ui: &Ui, title: &str, detail: &str) {
    gtk::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail.chars().take(2000).collect::<String>())
        .build()
        .show(Some(&ui.window));
}

/// Вопрос с несколькими вариантами; первая кнопка — «Отмена».
fn choose(ui: &Ui, title: &str, detail: &str, options: &[&str], then: impl FnOnce(&Ui, usize) + 'static) {
    let mut buttons = vec!["Отмена"];
    buttons.extend_from_slice(options);
    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail)
        .buttons(buttons)
        .cancel_button(0)
        .build();
    let ui = ui.clone();
    dialog.choose(Some(&ui.window.clone()), None::<&gio::Cancellable>, move |result| {
        if let Ok(index) = result
            && index > 0
        {
            then(&ui, index as usize - 1);
        }
    });
}

pub fn confirm(ui: &Ui, title: &str, detail: &str, yes: &str, then: impl FnOnce(&Ui) + 'static) {
    choose(ui, title, detail, &[yes], move |ui, _| then(ui));
}

pub fn conflict(ui: &Ui, then: impl FnOnce(&Ui, Conflict) + 'static) {
    choose(
        ui,
        "Некоторые файлы уже существуют",
        "Что с ними сделать?",
        &["Пропустить", "Переименовать новые", "Заменить"],
        move |ui, i| then(ui, [Conflict::Skip, Conflict::Rename, Conflict::Overwrite][i]),
    );
}

/// Что добавлять: GTK не умеет выбирать файлы и папки одним диалогом.
pub fn files_or_folders(ui: &Ui, then: fn(&Ui, Vec<PathBuf>)) {
    choose(ui, "Что добавить?", "Можно также перетащить всё мышью в окно.", &["Папки", "Файлы"], move |ui, i| {
        let dialog = gtk::FileDialog::builder().modal(true).build();
        let window = ui.window.clone();
        let ui = ui.clone();
        let done = move |result: Result<gio::ListModel, glib::Error>| {
            let Ok(list) = result else { return };
            let paths: Vec<PathBuf> = (0..list.n_items())
                .filter_map(|i| list.item(i).and_downcast::<gio::File>())
                .filter_map(|f| f.path())
                .collect();
            if !paths.is_empty() {
                then(&ui, paths);
            }
        };
        if i == 0 {
            dialog.select_multiple_folders(Some(&window), None::<&gio::Cancellable>, done);
        } else {
            dialog.open_multiple(Some(&window), None::<&gio::Cancellable>, done);
        }
    });
}

fn modal(ui: &Ui, title: &str) -> (gtk::Window, gtk::Box) {
    let window = gtk::Window::builder()
        .title(title)
        .transient_for(&ui.window)
        .modal(true)
        .resizable(false)
        .default_width(360)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    window.set_child(Some(&content));
    (window, content)
}

fn buttons(window: &gtk::Window, content: &gtk::Box, ok: &str) -> gtk::Button {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Отмена");
    let accept = gtk::Button::with_label(ok);
    accept.add_css_class("suggested-action");
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(w) = weak.upgrade() {
            w.close();
        }
    });
    row.append(&cancel);
    row.append(&accept);
    content.append(&row);
    window.set_default_widget(Some(&accept));
    accept
}

pub fn password(ui: &Ui, title: &str, then: impl FnOnce(&Ui, String) + 'static) {
    let (window, content) = modal(ui, "Пароль");
    content.append(&gtk::Label::new(Some(title)));
    let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
    content.append(&entry);
    let ok = buttons(&window, &content, "OK");
    let ui = ui.clone();
    let then = Cell::new(Some(then));
    let weak = window.downgrade();
    ok.connect_clicked(move |_| {
        let text = entry.text().to_string();
        if text.is_empty() {
            return;
        }
        if let (Some(window), Some(then)) = (weak.upgrade(), then.take()) {
            window.close();
            then(&ui, text);
        }
    });
    window.present();
}

pub fn create(ui: &Ui, inputs: Vec<PathBuf>) {
    if ui.state.borrow().job.is_some() {
        return;
    }
    let (window, content) = modal(ui, "Новый архив");
    content.append(&gtk::Label::new(Some(&format!("Элементов: {}", inputs.len()))));
    let names: Vec<&str> = Format::ALL.iter().map(|f| f.ext()).collect();
    let format = gtk::DropDown::from_strings(&names);
    content.append(&format);
    let password = gtk::PasswordEntry::builder()
        .show_peek_icon(true)
        .placeholder_text("Пароль (необязательно)")
        .activates_default(true)
        .build();
    content.append(&password);
    let repeat = gtk::PasswordEntry::builder()
        .show_peek_icon(true)
        .placeholder_text("Повторите пароль")
        .activates_default(true)
        .build();
    content.append(&repeat);
    let mismatch = gtk::Label::new(Some("Пароли не совпадают"));
    mismatch.add_css_class("error");
    mismatch.set_visible(false);
    content.append(&mismatch);
    let (entry, again) = (password.clone(), repeat.clone());
    format.connect_selected_notify(move |d| {
        let can = Format::ALL[d.selected() as usize].can_encrypt();
        entry.set_sensitive(can);
        again.set_sensitive(can);
        if !can {
            entry.set_text("");
            again.set_text("");
        }
    });
    let ok = buttons(&window, &content, "Создать…");
    let ui = ui.clone();
    let inputs = Rc::new(inputs);
    let weak = window.downgrade();
    ok.connect_clicked(move |_| {
        let Some(window) = weak.upgrade() else { return };
        let chosen = Format::ALL[format.selected() as usize];
        // Опечатка в пароле заперла бы архив навсегда.
        if password.text() != repeat.text() {
            mismatch.set_visible(true);
            return;
        }
        let secret = Some(password.text().to_string()).filter(|p| !p.is_empty());
        window.close();
        save(&ui, inputs.to_vec(), chosen, secret);
    });
    window.present();
}

fn save(ui: &Ui, inputs: Vec<PathBuf>, format: Format, password: Option<String>) {
    let first = &inputs[0];
    let base = if inputs.len() == 1 { first.file_name() } else { first.parent().and_then(|p| p.file_name()) };
    let base = base.map_or_else(|| "archive".into(), |n| n.to_string_lossy().into_owned());
    let dialog = gtk::FileDialog::builder()
        .title("Сохранить архив")
        .modal(true)
        .initial_name(format!("{base}.{}", format.ext()))
        .build();
    if let Some(parent) = first.parent() {
        dialog.set_initial_folder(Some(&gio::File::for_path(parent)));
    }
    let ui = ui.clone();
    dialog.save(Some(&ui.window.clone()), None::<&gio::Cancellable>, move |result| {
        let Some(output) = result.ok().and_then(|f| f.path()) else { return };
        let (target, secret) = (output.clone(), password.clone());
        run_job(
            &ui,
            "Создаю архив…",
            move |ctx| oxidizip::create(&inputs, &target, format, secret.as_deref(), ctx),
            move |ui, result| match result {
                Ok(()) => open(ui, output, password, |_| {}),
                Err(e) => report(ui, e),
            },
        );
    });
}

//! Временная папка распаковки: проверка содержимого и перенос в назначение.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{CWD, RenameFlags, renameat_with};

use crate::backend::normalize;
use crate::{Entry, Error, Result};

/// Что делать, если файл уже существует.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Skip,
    Overwrite,
    Rename,
}

/// Даёт распакованному имена из листинга, когда они перекодированы (CP866/1251).
/// Листинг — единственный источник правды; папки объединяются, файлы не затираются.
pub fn apply_names(root: &Path, entries: &[Entry], warnings: &mut Vec<String>) -> Result<()> {
    // Ни на одном участке пути не должно быть ссылки из архива.
    let through_link = |p: &Path| {
        p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty()).any(|a| is_link(&root.join(a)))
    };
    let mut emptied = BTreeSet::new();
    for entry in entries {
        let raw = normalize(entry.raw.as_bytes());
        if raw == entry.path || entry.raw.is_empty() || through_link(&raw) {
            continue;
        }
        let from = root.join(&raw);
        let Ok(meta) = fs::symlink_metadata(&from) else {
            continue;
        };
        emptied.extend(raw.ancestors().filter(|a| !a.as_os_str().is_empty()).map(Path::to_path_buf));
        if through_link(&entry.path) {
            continue;
        }
        let to = root.join(&entry.path);
        let moved = if meta.is_dir() {
            fs::create_dir_all(&to)
        } else {
            to.parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| rename_new(&from, &free_name(&to)))
        };
        if let Err(e) = moved {
            warnings.push(format!("оставлено исходное имя для {}: {e}", entry.path.display()));
        }
    }
    // Опустевшие папки с нечитаемыми именами, начиная с самых глубоких.
    for dir in emptied.iter().rev() {
        let _ = fs::remove_dir(root.join(dir));
    }
    Ok(())
}

pub struct Stage {
    dir: tempfile::TempDir,
}

impl Stage {
    pub fn new(dest: &Path) -> Result<Stage> {
        // Внутри назначения: та же файловая система, перенос — это rename.
        let dir = tempfile::Builder::new().prefix(".oxidizip-").tempdir_in(dest)?;
        Ok(Stage { dir })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn commit(
        &self,
        selection: &[PathBuf],
        dest: &Path,
        conflict: Conflict,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let root = self.path();
        sanitize(root, root, warnings)?;
        if selection.is_empty() {
            for child in fs::read_dir(root)? {
                let child = child?;
                place(&child.path(), &dest.join(child.file_name()), conflict, warnings)?;
            }
            return Ok(());
        }
        let selected_set: HashSet<&Path> = selection.iter().map(PathBuf::as_path).collect();
        let mut placed = HashSet::new();
        for selected in selection {
            let from = root.join(selected);
            // Путь не должен проходить через ссылку, созданную архивом.
            let through_link = selected
                .ancestors()
                .skip(1)
                .filter(|a| !a.as_os_str().is_empty())
                .any(|a| is_link(&root.join(a)));
            let name = selected.file_name().unwrap_or_default();
            if through_link || fs::symlink_metadata(&from).is_err() {
                // Уже перенесён вместе с выбранной родительской папкой — не ошибка.
                if !selected.ancestors().skip(1).any(|a| selected_set.contains(a)) {
                    warnings.push(format!("не удалось распаковать: {}", selected.display()));
                }
                continue;
            }
            // Ссылка, допустимая внутри архива, после переноса одного элемента
            // может смотреть за пределы назначения: проверяем от нового корня.
            let meta = fs::symlink_metadata(&from)?;
            if meta.is_dir() {
                sanitize(&from, &from, warnings)?;
            } else if meta.file_type().is_symlink() {
                let parent = from.parent().unwrap_or(root);
                if !link_stays_inside(parent, &from, &fs::read_link(&from)?) {
                    warnings.push(format!(
                        "пропущена ссылка за пределы выбранного: {}",
                        selected.display()
                    ));
                    continue;
                }
            }
            // Одноимённые из разных папок не должны затирать друг друга.
            let conflict = if placed.insert(name) { conflict } else { Conflict::Rename };
            place(&from, &dest.join(name), conflict, warnings)?;
        }
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Папки без права записи мешают удалить временное содержимое.
        make_writable(self.dir.path());
    }
}

fn make_writable(dir: &Path) {
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    for child in fs::read_dir(dir).into_iter().flatten().flatten() {
        if child.file_type().is_ok_and(|t| t.is_dir()) {
            make_writable(&child.path());
        }
    }
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Убирает устройства, FIFO, выходящие наружу ссылки и биты setuid/setgid.
fn sanitize(root: &Path, dir: &Path, warnings: &mut Vec<String>) -> Result<()> {
    fs::set_permissions(
        dir,
        fs::Permissions::from_mode((fs::symlink_metadata(dir)?.permissions().mode() & 0o777) | 0o700),
    )?;
    for child in fs::read_dir(dir)? {
        let path = child?.path();
        let meta = fs::symlink_metadata(&path)?;
        let kind = meta.file_type();
        let shown = path.strip_prefix(root).unwrap_or(&path).display().to_string();
        if kind.is_dir() {
            sanitize(root, &path, warnings)?;
        } else if kind.is_file() {
            let mode = (meta.permissions().mode() & 0o777) | 0o600;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            if !link_stays_inside(root, &path, &target) {
                fs::remove_file(&path)?;
                // 7z переписывает абсолютные цели в путь внутри временной папки.
                let original = target
                    .strip_prefix(root)
                    .map_or(target.clone(), |t| Path::new("/").join(t));
                warnings.push(format!(
                    "пропущена ссылка за пределы архива: {shown} → {}",
                    original.display()
                ));
            }
        } else {
            fs::remove_file(&path)?;
            warnings.push(format!("пропущен специальный файл: {shown}"));
        }
    }
    Ok(())
}

/// Разрешены только относительные цели: `..` лишь в начале и не выше корня,
/// дальше — без `..` и без прохода через другие ссылки.
fn link_stays_inside(root: &Path, link: &Path, target: &Path) -> bool {
    let Some(mut at) = link.parent().map(Path::to_path_buf) else {
        return false;
    };
    let mut descended = false;
    let parts: Vec<Component> = target.components().collect();
    for (i, part) in parts.iter().enumerate() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if !descended && at != root => {
                at.pop();
            }
            Component::Normal(name) => {
                descended = true;
                at.push(name);
                if i + 1 < parts.len() && is_link(&at) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// `name (1).ext`, `name (2).ext`, …
pub fn free_name(path: &Path) -> PathBuf {
    let mut candidate = path.to_path_buf();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut n = 1;
    while fs::symlink_metadata(&candidate).is_ok() {
        candidate = path.with_file_name(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    candidate
}

fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {
            // Файловая система без RENAME_NOREPLACE.
            if fs::symlink_metadata(to).is_ok() {
                return Err(ErrorKind::AlreadyExists.into());
            }
            fs::rename(from, to)
        }
        Err(e) => Err(e.into()),
    }
}

/// Переносит `from` в `to`, объединяя папки. Ссылки в назначении не проходятся.
fn place(from: &Path, to: &Path, conflict: Conflict, warnings: &mut Vec<String>) -> Result<()> {
    match rename_new(from, to) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let source = fs::symlink_metadata(from)?;
    let target = fs::symlink_metadata(to)?;
    if source.is_dir() && target.is_dir() {
        for child in fs::read_dir(from)? {
            let child = child?;
            place(&child.path(), &to.join(child.file_name()), conflict, warnings)?;
        }
        return Ok(());
    }
    match conflict {
        Conflict::Skip => {}
        Conflict::Rename => rename_new(from, &free_name(to))?,
        Conflict::Overwrite if source.is_dir() || target.is_dir() => {
            warnings.push(format!("не заменено (файл и папка): {}", to.display()));
        }
        Conflict::Overwrite => fs::rename(from, to).map_err(Error::Io)?,
    }
    Ok(())
}

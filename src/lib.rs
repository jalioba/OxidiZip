//! Движок OxidiZip: работа с архивами через `7z` и `bsdtar`, без зависимости от GTK.
//!
//! Распаковка всегда идёт во временную папку внутри назначения, содержимое
//! проверяется и только потом переносится на место.

mod backend;
mod runner;
mod staging;

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub use staging::Conflict;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("требуется пароль")]
    NeedPassword,
    #[error("неверный пароль")]
    WrongPassword,
    #[error("формат не поддерживается: {0}")]
    Unsupported(String),
    #[error("не найдена программа «{0}»")]
    ToolMissing(&'static str),
    #[error("отменено")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
    #[error("ошибка ввода-вывода: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Запись внутри архива.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    /// Нормализованный путь для показа и переноса: без `./`, `/` в начале и `..`.
    pub path: PathBuf,
    /// Имя так, как его знает архиватор (нужно для удаления и выборочной распаковки).
    pub raw: OsString,
    pub is_dir: bool,
    pub size: u64,
    pub modified: String,
    pub encrypted: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub password: Option<String>,
    /// Кодовая страница имён в старых zip (866, 1251).
    pub codepage: Option<u32>,
}

/// Отмена и прогресс, общие с интерфейсом.
#[derive(Debug, Clone, Default)]
pub struct Ctx {
    cancel: Arc<AtomicBool>,
    percent: Arc<AtomicU32>,
}

impl Ctx {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
    /// 0..=100; 0 означает «пока неизвестно».
    pub fn percent(&self) -> u32 {
        self.percent.load(Ordering::Relaxed)
    }
    fn set_percent(&self, p: u32) {
        self.percent.store(p.min(100), Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// tar, сжатые tar, cpio, rpm — читаются bsdtar.
    Tar,
    /// Всё остальное — 7-Zip.
    SevenZip,
}

#[derive(Debug)]
pub struct Archive {
    pub path: PathBuf,
    pub kind: Kind,
    pub entries: Vec<Entry>,
    /// Оглавление 7z зашифровано: без пароля не видно даже имён.
    pub hidden_names: bool,
    /// Тип по сигнатуре, если в архив можно добавлять и удалять (zip или 7z).
    pub container: Option<Format>,
}

impl Archive {
    pub fn open(path: &Path, opts: &Options, ctx: &Ctx) -> Result<Archive> {
        let path = fs::canonicalize(first_volume(path))?;
        if !path.is_file() {
            return Err(Error::Unsupported("это не файл".into()));
        }
        let mut kind = detect(&path)?;
        let mut hidden_names = false;
        let entries = match kind {
            Kind::Tar => match backend::tar_list(&path, ctx) {
                Err(Error::Unsupported(_)) => {
                    // Одиночный сжатый файл (file.gz): bsdtar его не читает.
                    kind = Kind::SevenZip;
                    backend::seven_list(&path, opts, ctx)?
                }
                other => other?,
            },
            Kind::SevenZip => {
                let probe = Options { password: None, ..opts.clone() };
                match backend::seven_list(&path, &probe, ctx) {
                    Err(Error::NeedPassword) if opts.password.is_some() => {
                        hidden_names = true;
                        backend::seven_list(&path, opts, ctx)?
                    }
                    // То, что читает только libarchive: старый tar без сигнатуры, lzip…
                    Err(Error::Unsupported(message)) => match backend::tar_list(&path, ctx) {
                        Ok(entries) => {
                            kind = Kind::Tar;
                            entries
                        }
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        Err(_) => return Err(Error::Unsupported(message)),
                    },
                    other => other?,
                }
            }
        };
        let container = container_of(&path);
        Ok(Archive { path, kind, entries, hidden_names, container })
    }

    pub fn encrypted(&self) -> bool {
        self.hidden_names || self.entries.iter().any(|e| e.encrypted)
    }

    /// Добавлять и удалять умеем только в zip и 7z.
    pub fn writable(&self) -> bool {
        // Только для чтения, в том числе копия из другого архива: правки пропали бы.
        self.kind == Kind::SevenZip
            && self.container.is_some()
            && fs::metadata(&self.path).is_ok_and(|m| !m.permissions().readonly())
    }

    /// Будут ли затёрты уже существующие файлы при распаковке в `dest`.
    pub fn clashes(&self, selection: &[PathBuf], dest: &Path) -> bool {
        let selected: HashSet<&Path> = selection.iter().map(PathBuf::as_path).collect();
        let mut names = HashSet::new();
        self.entries.iter().filter(|e| !e.is_dir).any(|e| {
            let target = if selected.is_empty() {
                e.path.as_path()
            } else {
                let Some(top) = e.path.ancestors().find(|a| selected.contains(a)) else {
                    return false;
                };
                let base = top.parent().unwrap_or(Path::new(""));
                e.path.strip_prefix(base).unwrap_or(&e.path)
            };
            // Два выбранных файла с одним именем тоже конфликтуют.
            !names.insert(target.to_path_buf()) || fs::symlink_metadata(dest.join(target)).is_ok()
        })
    }

    /// Файлы архива, которые заменит добавление `inputs`.
    pub fn replaced_by(&self, inputs: &[PathBuf], ctx: &Ctx) -> Result<Vec<PathBuf>> {
        let files: HashSet<&Path> =
            self.entries.iter().filter(|e| !e.is_dir).map(|e| e.path.as_path()).collect();
        let mut found = Vec::new();
        let mut queue: Vec<(PathBuf, PathBuf)> = inputs
            .iter()
            .filter_map(|i| Some((i.clone(), PathBuf::from(i.file_name()?))))
            .collect();
        while let Some((disk, inside)) = queue.pop() {
            if ctx.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if fs::symlink_metadata(&disk).is_ok_and(|m| m.is_dir()) {
                for child in fs::read_dir(&disk).into_iter().flatten().flatten() {
                    queue.push((child.path(), inside.join(child.file_name())));
                }
            } else if files.contains(inside.as_path()) {
                found.push(inside);
            }
        }
        found.sort();
        Ok(found)
    }

    /// Распаковать в `dest`. Пустой `selection` — всё. Выбранные элементы кладутся
    /// прямо в `dest` под своим именем. Возвращает список предупреждений.
    pub fn extract(
        &self,
        selection: &[PathBuf],
        dest: &Path,
        conflict: Conflict,
        opts: &Options,
        ctx: &Ctx,
    ) -> Result<Vec<String>> {
        if selection.iter().any(|p| !is_safe_relative(p)) {
            return Err(Error::Failed("недопустимый путь в выборке".into()));
        }
        fs::create_dir_all(dest)?;
        let dest = fs::canonicalize(dest)?;
        let selected: HashSet<&Path> = selection.iter().map(PathBuf::as_path).collect();
        // bsdtar всегда распаковывает архив целиком.
        let all = selection.is_empty() || self.kind == Kind::Tar;
        let need: u64 = self
            .entries
            .iter()
            .filter(|e| all || e.path.ancestors().any(|a| selected.contains(a)))
            .fold(0u64, |a, e| a.saturating_add(e.size));
        let free = runner::free_space(&dest)?;
        if need > free {
            return Err(Error::Failed(format!(
                "недостаточно места: нужно {}, свободно {}",
                human_size(need),
                human_size(free)
            )));
        }

        let mut stage = staging::Stage::new(&dest)?;
        let names: Vec<&OsStr> = self
            .entries
            .iter()
            .filter(|e| selected.contains(e.path.as_path()))
            .map(|e| e.raw.as_os_str())
            .collect();
        let mut warnings = Vec::new();
        match self.kind {
            Kind::Tar => {
                backend::tar_extract(&self.path, stage.path(), ctx, &mut warnings)?;
                // bsdtar не сверяет контрольную сумму сжатого потока.
                backend::check_stream(&self.path, ctx)?;
            }
            Kind::SevenZip => {
                // Каталоги, которых нет в оглавлении, и слишком длинный argv —
                // распаковываем целиком и переносим только выбранное.
                let partial = names.len() == selection.len()
                    && names.iter().all(|n| !n.is_empty())
                    && names.iter().map(|n| n.len() + 1).sum::<usize>() < 100_000;
                let pick: &[&OsStr] = if partial { &names } else { &[] };
                backend::seven_extract(&self.path, pick, stage.path(), opts, ctx, &mut warnings)?;
                staging::apply_names(stage.path(), &self.entries, &mut warnings)?;
                let missing = selection
                    .iter()
                    .any(|s| fs::symlink_metadata(stage.path().join(s)).is_err());
                if !pick.is_empty() && missing {
                    // Заново в чистую папку, иначе уже переименованное задвоится.
                    drop(stage);
                    stage = staging::Stage::new(&dest)?;
                    warnings.clear();
                    backend::seven_extract(&self.path, &[], stage.path(), opts, ctx, &mut warnings)?;
                    staging::apply_names(stage.path(), &self.entries, &mut warnings)?;
                }
            }
        }
        if ctx.is_cancelled() {
            return Err(Error::Cancelled);
        }
        stage.commit(selection, &dest, conflict, &mut warnings)?;
        Ok(warnings)
    }

    /// Проверить целостность.
    pub fn test(&self, opts: &Options, ctx: &Ctx) -> Result<()> {
        match self.kind {
            Kind::Tar => {
                backend::tar_list(&self.path, ctx)?;
                backend::check_stream(&self.path, ctx)
            }
            Kind::SevenZip => backend::seven_test(&self.path, &[], opts, ctx).map(drop),
        }
    }

    /// Добавить файлы в корень zip/7z. Работаем на копии, оригинал заменяется в конце.
    pub fn add(&self, inputs: &[PathBuf], opts: &Options, ctx: &Ctx) -> Result<()> {
        guard_self_inclusion(inputs, &self.path)?;
        if self.encrypted() {
            self.verify_password(opts, ctx)?;
        }
        self.modify(|copy, format| {
            backend::seven_add(copy, inputs, format, self.hidden_names, opts, ctx)
        })
    }

    pub fn delete(&self, selection: &[PathBuf], opts: &Options, ctx: &Ctx) -> Result<()> {
        let selected: HashSet<&Path> = selection.iter().map(PathBuf::as_path).collect();
        let names: Vec<&OsStr> = self
            .entries
            .iter()
            .filter(|e| e.path.ancestors().any(|a| selected.contains(a)))
            .map(|e| e.raw.as_os_str())
            .collect();
        if names.is_empty() {
            return Err(Error::Failed("нечего удалять".into()));
        }
        if names.iter().map(|n| n.len() + 1).sum::<usize>() > 1_000_000 {
            return Err(Error::Failed("слишком много элементов для одного удаления".into()));
        }
        self.modify(|copy, format| backend::seven_delete(copy, &names, format, opts, ctx))
    }

    /// Иначе опечатка в пароле зашифрует новые файлы другим паролем.
    fn verify_password(&self, opts: &Options, ctx: &Ctx) -> Result<()> {
        if opts.password.is_none() {
            return Err(Error::NeedPassword);
        }
        let sample = self
            .entries
            .iter()
            .filter(|e| e.encrypted && !e.is_dir && !e.raw.is_empty())
            .min_by_key(|e| (e.size == 0, e.size));
        match sample {
            Some(e) => {
                if !backend::seven_test(&self.path, &[e.raw.as_os_str()], opts, ctx)? {
                    // Имя в листинге не совпало с настоящим: проверяем всё.
                    backend::seven_test(&self.path, &[], opts, ctx)?;
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn modify(&self, op: impl FnOnce(&Path, Format) -> Result<()>) -> Result<()> {
        let Some(format) = self.container.filter(|_| self.writable()) else {
            return Err(Error::Unsupported("изменять можно только zip и 7z".into()));
        };
        let parent = self.path.parent().unwrap_or(Path::new("/"));
        let tmp = tempfile::Builder::new().prefix(".oxidizip-").tempdir_in(parent)?;
        let copy = tmp.path().join(self.path.file_name().unwrap_or_default());
        let permissions = fs::metadata(&self.path)?.permissions();
        fs::copy(&self.path, &copy)?;
        op(&copy, format)?;
        // 7z пересоздаёт файл с правами по umask.
        fs::set_permissions(&copy, permissions)?;
        fs::rename(&copy, &self.path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    SevenZip,
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
}

impl Format {
    pub const ALL: [Format; 7] = [
        Format::SevenZip,
        Format::Zip,
        Format::TarZst,
        Format::TarXz,
        Format::TarGz,
        Format::TarBz2,
        Format::Tar,
    ];

    pub fn ext(self) -> &'static str {
        match self {
            Format::SevenZip => "7z",
            Format::Zip => "zip",
            Format::Tar => "tar",
            Format::TarGz => "tar.gz",
            Format::TarBz2 => "tar.bz2",
            Format::TarXz => "tar.xz",
            Format::TarZst => "tar.zst",
        }
    }

    pub fn can_encrypt(self) -> bool {
        matches!(self, Format::SevenZip | Format::Zip)
    }
}

/// Создать архив `output` из файлов и папок. Существующий файл заменяется.
pub fn create(
    inputs: &[PathBuf],
    output: &Path,
    format: Format,
    password: Option<&str>,
    ctx: &Ctx,
) -> Result<()> {
    if inputs.is_empty() {
        return Err(Error::Failed("нечего архивировать".into()));
    }
    if password.is_some() && !format.can_encrypt() {
        return Err(Error::Unsupported("этот формат не умеет шифрование".into()));
    }
    let inputs = inputs.iter().map(std::path::absolute).collect::<std::io::Result<Vec<_>>>()?;
    let output = std::path::absolute(output)?;
    let parent = output.parent().unwrap_or(Path::new("/"));
    guard_self_inclusion(&inputs, &output)?;
    let tmp = tempfile::Builder::new().prefix(".oxidizip-").tempdir_in(parent)?;
    let part = tmp.path().join(format!("part.{}", format.ext()));
    match format {
        Format::SevenZip | Format::Zip => {
            backend::seven_create(&part, &inputs, format, password, ctx)?
        }
        _ => backend::tar_create(&part, &inputs, format, ctx)?,
    }
    fs::rename(&part, &output)?;
    Ok(())
}

/// Архив не должен попадать внутрь самого себя, в том числе через ссылки.
fn guard_self_inclusion(inputs: &[PathBuf], archive: &Path) -> Result<()> {
    let parent = fs::canonicalize(archive.parent().unwrap_or(Path::new("/")))?;
    let inside = inputs.iter().any(|input| {
        // Ссылка сохраняется как ссылка, внутрь неё архиватор не заходит.
        fs::symlink_metadata(input).is_ok_and(|m| m.is_dir())
            && fs::canonicalize(input).is_ok_and(|i| parent.starts_with(i))
    });
    if inside {
        return Err(Error::Failed("архив находится внутри добавляемой папки".into()));
    }
    Ok(())
}

pub(crate) fn head_of(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(512);
    fs::File::open(path)?.take(512).read_to_end(&mut head)?;
    Ok(head)
}

fn container_of(path: &Path) -> Option<Format> {
    // Том многотомного архива (.001) изменить нельзя.
    let volume = path.extension().is_some_and(|e| e.as_encoded_bytes().iter().all(u8::is_ascii_digit));
    if volume {
        return None;
    }
    let head = head_of(path).ok()?;
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        Some(Format::Zip)
    } else if head.starts_with(b"7z\xbc\xaf\x27\x1c") {
        Some(Format::SevenZip)
    } else {
        None
    }
}

/// Формат по сигнатуре, а не по расширению.
pub fn detect(path: &Path) -> Result<Kind> {
    let head = head_of(path)?;
    const MAGIC: [&[u8]; 10] = [
        &[0x1f, 0x8b],                     // gzip
        b"BZh",                            // bzip2
        &[0xfd, b'7', b'z', b'X', b'Z', 0], // xz
        &[0x28, 0xb5, 0x2f, 0xfd],         // zstd
        &[0x04, 0x22, 0x4d, 0x18],         // lz4
        b"070701",                         // cpio
        b"070707",
        &[0xed, 0xab, 0xee, 0xdb], // rpm
        &[0x1f, 0x9d],             // compress (.Z)
        &[0x5d, 0, 0],             // lzma
    ];
    let tar = MAGIC.iter().any(|m| head.starts_with(m))
        || head.get(257..262) == Some(b"ustar".as_slice())
        || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("tar"));
    Ok(if tar { Kind::Tar } else { Kind::SevenZip })
}

/// Для многотомных архивов открывать нужно первый том.
pub fn first_volume(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return path.into();
    };
    let lower = name.to_ascii_lowercase();
    let mut candidate = None;
    if let Some(stem) = lower.strip_suffix(".rar")
        && let Some(at) = stem.rfind(".part")
    {
        let digits = &stem[at + 5..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let one = format!("{:0width$}", 1, width = digits.len());
            candidate = Some(format!("{}{}{}", &name[..at + 5], one, &name[stem.len()..]));
        }
    } else if let Some((stem, ext)) = lower.rsplit_once('.')
        && ext.len() == 3
        && ext.bytes().all(|b| b.is_ascii_digit())
    {
        candidate = Some(format!("{}.001", &name[..stem.len()]));
    }
    match candidate.map(|c| path.with_file_name(c)) {
        Some(c) if c.is_file() => c,
        _ => path.into(),
    }
}

pub fn is_safe_relative(p: &Path) -> bool {
    !p.as_os_str().is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Имя папки для «Распаковать сюда»: имя архива без расширений.
pub fn stem_of(archive: &Path) -> String {
    let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
    let stem = stem.strip_suffix(".tar").unwrap_or(stem);
    if stem.is_empty() || stem == "." || stem == ".." { "archive".into() } else { stem.into() }
}

/// Папка для «Распаковать сюда»: рядом с архивом; новая подпапка, если в корне
/// архива больше одного элемента.
pub fn here_dir(archive: &Archive) -> PathBuf {
    let parent = archive.path.parent().unwrap_or(Path::new("/")).to_path_buf();
    let mut top = archive.entries.iter().filter_map(|e| e.path.components().next());
    let first = top.next();
    if top.all(|c| Some(c) == first) {
        return parent;
    }
    staging::free_name(&parent.join(stem_of(&archive.path)))
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} Б") } else { format!("{value:.1} {}", UNITS[unit]) }
}

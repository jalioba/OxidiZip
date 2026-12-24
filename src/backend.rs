//! Команды и разбор вывода `7z` и `bsdtar`.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use encoding_rs::Encoding;

use crate::runner::{Input, Output, Run, run};
use crate::{Ctx, Entry, Error, Format, Options, Result};

const MAX_ENTRIES: usize = 1_000_000;

// ---------------------------------------------------------------- 7-Zip

fn seven(command: &str) -> Command {
    let mut cmd = Command::new("7z");
    cmd.args([command, "-sccUTF-8"]);
    cmd
}

/// 7z на Linux не перекодирует имена старых zip (`-mcp` игнорируется) и отдаёт
/// исходные байты, поэтому декодируем сами.
fn charset(archive: &Path, opts: &Options) -> Option<&'static Encoding> {
    let encoding = match opts.codepage? {
        866 => encoding_rs::IBM866,
        1251 => encoding_rs::WINDOWS_1251,
        _ => return None,
    };
    crate::head_of(archive).is_ok_and(|h| h.starts_with(b"PK")).then_some(encoding)
}

/// Имена в UTF-8 не трогаем. ASCII-байты (в том числе `/` и `.`) не меняются.
fn decode(name: &[u8], charset: Option<&'static Encoding>) -> Vec<u8> {
    match charset {
        Some(encoding) if std::str::from_utf8(name).is_err() => {
            encoding.decode_without_bom_handling(name).0.into_owned().into_bytes()
        }
        _ => name.to_vec(),
    }
}

/// 7z оставляет пустой файл на месте отклонённой ссылки; он мог бы затереть
/// настоящий файл в назначении.
fn remove_placeholders(stderr: &[u8], into: &Path) {
    for line in stderr.split(|&b| b == b'\n') {
        let Some(rest) = line
            .strip_prefix(b"ERROR: Dangerous link path was ignored : ")
            .or_else(|| line.strip_prefix(b"ERROR: Dangerous symbolic link path was ignored : "))
        else {
            continue;
        };
        // «имя : цель»; разделитель может встретиться и в самом имени.
        for (at, _) in rest.windows(3).enumerate().rev().filter(|(_, w)| *w == b" : ") {
            let name = Path::new(OsStr::from_bytes(&rest[..at]));
            let path = into.join(name);
            if crate::is_safe_relative(name)
                && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == 0)
            {
                let _ = std::fs::remove_file(path);
                break;
            }
        }
    }
}

/// Пароль всегда идёт через stdin: в argv его было бы видно в `ps`.
fn password_input(password: Option<&str>) -> Result<Input<'_>> {
    match password {
        Some(p) if p.contains(['\n', '\r', '\0']) => {
            Err(Error::Failed("пароль не может содержать перевод строки".into()))
        }
        Some(p) => Ok(Input::Password(p)),
        None => Ok(Input::None),
    }
}

/// Разобрать код возврата. `Ok(true)` — выполнено с предупреждениями.
fn check_seven(out: &Output, had_password: bool) -> Result<bool> {
    let code = out.status.code();
    if code == Some(0) {
        return Ok(false);
    }
    let contains = |text: &[u8], needle: &str| {
        text.windows(needle.len()).any(|w| w == needle.as_bytes())
    };
    let any = |needle| contains(&out.stderr, needle) || contains(&out.stdout, needle);
    let asked = any("Enter password") || any("encrypted archive");
    if !had_password && (asked || any("Wrong password")) {
        return Err(Error::NeedPassword);
    }
    if had_password && any("Wrong password") {
        return Err(Error::WrongPassword);
    }
    if code == Some(1) {
        return Ok(true);
    }
    let message = out.message();
    if any("Cannot open the file as") || any("Can't open as archive") {
        return Err(Error::Unsupported(message));
    }
    Err(Error::Failed(message))
}

pub fn seven_list(archive: &Path, opts: &Options, ctx: &Ctx) -> Result<Vec<Entry>> {
    let mut cmd = seven("l");
    cmd.arg("-slt");
    cmd.arg("--").arg(archive);
    let how = Run {
        input: password_input(opts.password.as_deref())?,
        keep_stdout: true,
        ..Run::default()
    };
    let out = run("7z", cmd, ctx, how)?;
    check_seven(&out, opts.password.is_some())?;
    let mut entries = parse_slt(&out.stdout, charset(archive, opts))?;
    // У одиночных gz/xz имя внутри не хранится.
    if let [only] = entries.as_mut_slice()
        && only.path.as_os_str().is_empty()
    {
        only.path = archive.file_stem().unwrap_or(OsStr::new("data")).into();
    }
    entries.retain(|e| !e.path.as_os_str().is_empty());
    Ok(entries)
}

fn parse_slt(stdout: &[u8], charset: Option<&'static Encoding>) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut current: Option<Entry> = None;
    // Комментарий zip печатается до списка и может подделать разделитель,
    // поэтому берём последний.
    let lines: Vec<&[u8]> = stdout.split(|&b| b == b'\n').collect();
    let Some(start) = lines.iter().rposition(|l| *l == b"----------") else {
        return Ok(entries);
    };
    // Запись без `Path` (голый .gz/.xz) получает пустой путь.
    for &line in &lines[start + 1..] {
        if line.is_empty() {
            entries.extend(current.take());
            if entries.len() > MAX_ENTRIES {
                return Err(Error::Failed("слишком много файлов в архиве".into()));
            }
            continue;
        }
        let Some(at) = line.windows(3).position(|w| w == b" = ") else {
            continue;
        };
        let (key, value) = (&line[..at], &line[at + 3..]);
        let entry = current.get_or_insert_with(Entry::default);
        let text = || String::from_utf8_lossy(value).into_owned();
        match key {
            b"Path" => {
                entry.raw = OsString::from_vec(value.to_vec());
                entry.path = normalize(&decode(value, charset));
            }
            b"Size" => entry.size = text().parse().unwrap_or(0),
            b"Modified" => entry.modified = text().chars().take(19).collect(),
            b"Encrypted" => entry.encrypted = value == b"+",
            b"Folder" => entry.is_dir |= value == b"+",
            b"Attributes" => entry.is_dir |= value.starts_with(b"D"),
            _ => {}
        }
    }
    entries.extend(current);
    Ok(entries)
}

/// Убирает `./`, ведущий `/` и `..`, чтобы путь можно было безопасно показать.
pub fn normalize(raw: &[u8]) -> PathBuf {
    Path::new(OsStr::from_bytes(raw))
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect()
}

pub fn seven_extract(
    archive: &Path,
    names: &[&OsStr],
    into: &Path,
    opts: &Options,
    ctx: &Ctx,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let mut cmd = seven("x");
    cmd.args(["-y", "-aoa", "-spd", "-bsp1", "-bb0"]);
    let mut target = OsString::from("-o");
    target.push(into);
    cmd.arg(target).arg("--").arg(archive).args(names);
    let how = Run {
        input: password_input(opts.password.as_deref())?,
        progress: true,
        watch: Some(into),
        ..Run::default()
    };
    let out = run("7z", cmd, ctx, how)?;
    remove_placeholders(&out.stderr, into);
    match check_seven(&out, opts.password.is_some()) {
        Ok(true) => warnings.push(out.message()),
        Ok(false) => {}
        // 7z отказывается создавать опасные ссылки и возвращает ошибку;
        // остальное распаковано нормально.
        Err(Error::Failed(message)) if only_link_errors(&out.stderr) => warnings.push(message),
        Err(e) => return Err(e),
    }
    Ok(())
}

fn only_link_errors(stderr: &[u8]) -> bool {
    // Обрезанный поток ошибок мог потерять что-то важное.
    if stderr.len() >= crate::runner::TAIL_CAP {
        return false;
    }
    let text = String::from_utf8_lossy(stderr);
    let mut errors = text.lines().filter(|l| l.starts_with("ERROR:")).peekable();
    errors.peek().is_some()
        // Только по началу строки: имя файла может содержать любые слова.
        && errors.all(|l| {
            l.starts_with("ERROR: Dangerous link path was ignored")
                || l.starts_with("ERROR: Dangerous symbolic link path was ignored")
        })
}

/// Пустой `names` — проверить всё. `false` — по этим именам ничего не нашлось.
pub fn seven_test(archive: &Path, names: &[&OsStr], opts: &Options, ctx: &Ctx) -> Result<bool> {
    let mut cmd = seven("t");
    cmd.args(["-bsp1", "-spd"]);
    cmd.arg("--").arg(archive).args(names);
    let how = Run {
        input: password_input(opts.password.as_deref())?,
        progress: true,
        ..Run::default()
    };
    let out = run("7z", cmd, ctx, how)?;
    if check_seven(&out, opts.password.is_some())? {
        return Err(Error::Failed(out.message()));
    }
    Ok(!String::from_utf8_lossy(&out.stdout).contains("No files to process"))
}

/// Проверить контрольные суммы внешнего слоя сжатого tar.
pub fn check_stream(archive: &Path, ctx: &Ctx) -> Result<()> {
    const STREAMS: [&[u8]; 4] =
        [&[0x1f, 0x8b], b"BZh", &[0xfd, b'7', b'z', b'X', b'Z', 0], &[0x28, 0xb5, 0x2f, 0xfd]];
    let head = crate::head_of(archive)?;
    if !STREAMS.iter().any(|m| head.starts_with(m)) {
        return Ok(());
    }
    let mut cmd = seven("t");
    cmd.arg("-bsp1").arg("--").arg(archive);
    let out = run("7z", cmd, ctx, Run { progress: true, ..Run::default() })?;
    let text = String::from_utf8_lossy(&out.stderr);
    // Хвостовые нули после потока — не повреждение.
    if ["CRC Failed", "Data Error", "Unexpected end"].iter().any(|s| text.contains(s)) {
        return Err(Error::Failed(format!("архив повреждён\n{}", out.message())));
    }
    Ok(())
}

/// 7z не принимает в zip пароли не из ASCII и молча падает с E_INVALIDARG.
fn check_zip_password(format: Format, password: Option<&str>) -> Result<()> {
    if format == Format::Zip && password.is_some_and(|p| !p.is_ascii()) {
        return Err(Error::Failed(
            "пароль zip может состоять только из латиницы, цифр и знаков; или выберите 7z".into(),
        ));
    }
    Ok(())
}

fn unique_names(inputs: &[PathBuf]) -> Result<()> {
    let mut seen = HashSet::new();
    for input in inputs {
        let Some(name) = input.file_name() else {
            return Err(Error::Failed(format!("нельзя добавить {}", input.display())));
        };
        if !seen.insert(name) {
            return Err(Error::Failed(format!(
                "два элемента с одинаковым именем: {}",
                name.to_string_lossy()
            )));
        }
    }
    Ok(())
}

/// `-snl`: сохранять символические ссылки как ссылки, а не читать их цель.
fn seven_write(
    archive: &Path,
    inputs: &[PathBuf],
    flags: &[&str],
    password: Option<&str>,
    ctx: &Ctx,
) -> Result<()> {
    unique_names(inputs)?;
    let inputs = inputs.iter().map(std::path::absolute).collect::<std::io::Result<Vec<_>>>()?;
    if inputs.iter().map(|i| i.as_os_str().len() + 1).sum::<usize>() > 1_000_000 {
        return Err(Error::Failed("слишком много файлов, добавьте папку целиком".into()));
    }
    let mut cmd = seven("a");
    cmd.args(["-bsp1", "-bb0", "-spd", "-snl"]).args(flags);
    if password.is_some() {
        cmd.arg("-p");
    }
    cmd.arg("--").arg(archive).args(&inputs);
    let how = Run { input: password_input(password)?, progress: true, ..Run::default() };
    let out = run("7z", cmd, ctx, how)?;
    // При создании предупреждение означает, что часть файлов не попала в архив.
    if check_seven(&out, password.is_some())? {
        return Err(Error::Failed(out.message()));
    }
    Ok(())
}

pub fn seven_create(
    archive: &Path,
    inputs: &[PathBuf],
    format: Format,
    password: Option<&str>,
    ctx: &Ctx,
) -> Result<()> {
    check_zip_password(format, password)?;
    let flags: &[&str] = match (format, password.is_some()) {
        (Format::Zip, true) => &["-tzip", "-mem=AES256"],
        (Format::Zip, false) => &["-tzip"],
        (_, true) => &["-t7z", "-mhe=on"],
        (_, false) => &["-t7z"],
    };
    seven_write(archive, inputs, flags, password, ctx)
}

pub fn seven_add(
    archive: &Path,
    inputs: &[PathBuf],
    format: Format,
    hidden_names: bool,
    opts: &Options,
    ctx: &Ctx,
) -> Result<()> {
    check_zip_password(format, opts.password.as_deref())?;
    // Тип задаём явно: расширение может не совпадать с содержимым (.apk и т. п.).
    let flags: &[&str] = match (format, opts.password.is_some()) {
        (Format::Zip, true) => &["-tzip", "-mem=AES256"],
        (Format::Zip, false) => &["-tzip"],
        _ if hidden_names => &["-t7z", "-mhe=on"],
        _ => &["-t7z"],
    };
    seven_write(archive, inputs, flags, opts.password.as_deref(), ctx)
}

pub fn seven_delete(
    archive: &Path,
    names: &[&OsStr],
    format: Format,
    opts: &Options,
    ctx: &Ctx,
) -> Result<()> {
    let mut cmd = seven("d");
    cmd.args(["-bsp1", "-spd"]);
    cmd.arg(if format == Format::Zip { "-tzip" } else { "-t7z" });
    cmd.arg("--").arg(archive).args(names);
    let how = Run {
        input: password_input(opts.password.as_deref())?,
        progress: true,
        ..Run::default()
    };
    let out = run("7z", cmd, ctx, how)?;
    if check_seven(&out, opts.password.is_some())? {
        return Err(Error::Failed(out.message()));
    }
    Ok(())
}

// ---------------------------------------------------------------- bsdtar

fn check_tar(out: &Output) -> Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let message = out.message();
    if message.contains("Unrecognized archive format") {
        Err(Error::Unsupported(message))
    } else {
        Err(Error::Failed(message))
    }
}

/// Листинг в формате mtree: одна запись на строку, имена в восьмеричных escape.
pub fn tar_list(archive: &Path, ctx: &Ctx) -> Result<Vec<Entry>> {
    let mut source = OsString::from("@");
    source.push(archive);
    let mut cmd = Command::new("bsdtar");
    cmd.args(["-c", "-f", "-", "--format=mtree", "--options=!all,type,size,time"]).arg(source);
    let out = run("bsdtar", cmd, ctx, Run { keep_stdout: true, ..Run::default() })?;
    check_tar(&out)?;

    let mut entries = Vec::new();
    for line in out.stdout.split(|&b| b == b'\n') {
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let mut fields = line.split(|&b| b == b' ');
        let raw = unescape(fields.next().unwrap_or_default());
        let path = normalize(&raw);
        if path.as_os_str().is_empty() {
            continue;
        }
        let mut entry = Entry { path, raw: OsString::from_vec(raw), ..Entry::default() };
        for field in fields {
            let text = String::from_utf8_lossy(field);
            match text.split_once('=') {
                Some(("type", v)) => entry.is_dir = v == "dir",
                Some(("size", v)) => entry.size = v.parse().unwrap_or(0),
                Some(("time", v)) => {
                    let secs = v.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    entry.modified = format_time(secs);
                }
                _ => {}
            }
        }
        entries.push(entry);
        if entries.len() > MAX_ENTRIES {
            return Err(Error::Failed("слишком много файлов в архиве".into()));
        }
    }
    Ok(entries)
}

fn unescape(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let octal = text.get(i + 1..i + 4).filter(|d| {
            text[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c))
        });
        if let Some(d) = octal {
            out.push(d.iter().fold(0u8, |a, c| a.wrapping_mul(8).wrapping_add(c - b'0')));
            i += 4;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    out
}

/// Unix-время в `ГГГГ-ММ-ДД чч:мм:сс` (UTC), чтобы не тянуть chrono.
fn format_time(secs: i64) -> String {
    let (days, rest) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Алгоритм civil_from_days Говарда Хиннанта.
    let z = days.clamp(-1_000_000, 10_000_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// bsdtar по умолчанию (без `-P`) сам отбрасывает `..`, абсолютные пути и
/// запись сквозь символические ссылки.
pub fn tar_extract(
    archive: &Path,
    into: &Path,
    ctx: &Ctx,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let mut cmd = Command::new("bsdtar");
    cmd.args(["-x", "-f", "-", "--no-same-owner", "--no-same-permissions", "-C"]).arg(into);
    let how = Run { input: Input::File(archive), watch: Some(into), ..Run::default() };
    let out = run("bsdtar", cmd, ctx, how)?;
    match check_tar(&out) {
        Ok(()) => Ok(()),
        // Отклонены только опасные записи — остальное на месте.
        Err(Error::Failed(message)) if message.contains("delayed from previous errors") => {
            if std::fs::read_dir(into)?.next().is_none() {
                return Err(Error::Failed(message));
            }
            let text = String::from_utf8_lossy(&out.stderr);
            if ["Truncated", "Damaged", "No space"].iter().any(|s| text.contains(s)) {
                return Err(Error::Failed(message));
            }
            warnings.push(message);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub fn tar_create(output: &Path, inputs: &[PathBuf], format: Format, ctx: &Ctx) -> Result<()> {
    unique_names(inputs)?;
    // `-C dir ./name` на каждый вход: имена вида `-C` или `@x` не станут опциями.
    let mut cmd = Command::new("bsdtar");
    // `-f FILE`, а не stdout: иначе bsdtar дополняет хвост нулями и ломает zstd.
    cmd.args(["-c", "-f"]).arg(output);
    match format {
        Format::TarGz => {
            cmd.arg("--gzip");
        }
        Format::TarBz2 => {
            cmd.arg("--bzip2");
        }
        Format::TarXz => {
            cmd.args(["--xz", "--options=xz:threads=0"]);
        }
        Format::TarZst => {
            cmd.args(["--zstd", "--options=zstd:threads=0"]);
        }
        _ => {}
    }
    for input in inputs {
        let mut name = OsString::from("./");
        name.push(input.file_name().unwrap_or_default());
        cmd.arg("-C").arg(input.parent().unwrap_or(Path::new("/"))).arg(name);
    }
    let out = run("bsdtar", cmd, ctx, Run::default())?;
    check_tar(&out)
}

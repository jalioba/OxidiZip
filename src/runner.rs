//! Запуск внешних архиваторов: отмена, прогресс, пароль через stdin.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

use crate::{Ctx, Error, Result};

/// Меньше этого свободного места — останавливаем распаковку (защита от «бомб»).
const MIN_FREE: u64 = 200 * 1024 * 1024;
const LISTING_CAP: usize = 256 * 1024 * 1024;
pub const TAIL_CAP: usize = 64 * 1024;

pub enum Input<'a> {
    None,
    Password(&'a str),
    /// Подать файл в stdin и считать по нему прогресс.
    File(&'a Path),
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Хвост сообщений об ошибке для пользователя.
    pub fn message(&self) -> String {
        let source = if self.stderr.trim_ascii().is_empty() { &self.stdout } else { &self.stderr };
        let text = String::from_utf8_lossy(source);
        let lines: Vec<&str> =
            text.split(['\n', '\r', '\x08']).map(str::trim).filter(|l| !l.is_empty()).collect();
        lines[lines.len().saturating_sub(6)..].join("\n")
    }
}

pub struct Run<'a> {
    pub input: Input<'a>,
    /// Нужен ли весь stdout (листинг) или только хвост.
    pub keep_stdout: bool,
    /// stdout содержит проценты 7z.
    pub progress: bool,
    /// Следить за свободным местом здесь.
    pub watch: Option<&'a Path>,
}

impl Default for Run<'_> {
    fn default() -> Self {
        Run { input: Input::None, keep_stdout: false, progress: false, watch: None }
    }
}

pub fn free_space(dir: &Path) -> Result<u64> {
    let st = rustix::fs::statvfs(dir).map_err(std::io::Error::from)?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

pub fn run(tool: &'static str, mut cmd: Command, ctx: &Ctx, how: Run) -> Result<Output> {
    if ctx.is_cancelled() {
        return Err(Error::Cancelled);
    }
    ctx.set_percent(0);
    cmd.env("LC_ALL", "C.UTF-8")
        .process_group(0)
        .stdin(if matches!(how.input, Input::None) { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        ErrorKind::NotFound => Error::ToolMissing(tool),
        _ => Error::Io(e),
    })?;

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    thread::scope(|scope| {
        match how.input {
            Input::None => {}
            Input::Password(password) => {
                if let Some(mut pipe) = stdin.take() {
                    // EPIPE: архиватору пароль не понадобился.
                    // Дважды: добавляя в 7z с зашифрованным оглавлением, 7z спрашивает
                    // пароль и для чтения, и для записи.
                    let _ = write!(pipe, "{password}\n{password}\n");
                }
            }
            Input::File(path) => {
                let pipe = stdin.take();
                scope.spawn(move || {
                    let (Some(mut pipe), Ok(mut file)) = (pipe, std::fs::File::open(path)) else {
                        return;
                    };
                    let total = file.metadata().map_or(0, |m| m.len()).max(1);
                    let mut done = 0u64;
                    let mut buf = vec![0; 1 << 16];
                    while let Ok(n) = file.read(&mut buf) {
                        if n == 0 || pipe.write_all(&buf[..n]).is_err() {
                            break;
                        }
                        done += n as u64;
                        ctx.set_percent((done * 100 / total) as u32);
                    }
                });
            }
        }
        let cap = if how.keep_stdout { LISTING_CAP } else { TAIL_CAP };
        let progress = how.progress;
        let out = scope.spawn(move || drain(stdout, cap, progress.then_some(ctx)));
        let err = scope.spawn(move || drain(stderr, TAIL_CAP, None));
        let status = wait(&mut child, ctx, how.watch);
        let (stdout, overflow) = out.join().expect("stdout reader");
        let (stderr, _) = err.join().expect("stderr reader");
        let status = status?;
        if overflow && how.keep_stdout {
            return Err(Error::Failed("слишком большое оглавление архива".into()));
        }
        Ok(Output { status, stdout, stderr })
    })
}

/// Читает поток до конца, оставляя не больше `cap` последних байт.
fn drain(mut from: impl Read, cap: usize, progress: Option<&Ctx>) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut overflow = false;
    let mut buf = [0; 8192];
    let mut digits = 0u32;
    let mut in_number = false;
    while let Ok(n) = from.read(&mut buf) {
        if n == 0 {
            break;
        }
        if let Some(ctx) = progress {
            for &b in &buf[..n] {
                match b {
                    b'0'..=b'9' => {
                        digits = if in_number {
                            digits.saturating_mul(10).saturating_add(u32::from(b - b'0'))
                        } else {
                            u32::from(b - b'0')
                        };
                        in_number = true;
                    }
                    b'%' if in_number => {
                        ctx.set_percent(digits);
                        in_number = false;
                    }
                    _ => in_number = false,
                }
            }
        }
        data.extend_from_slice(&buf[..n]);
        if data.len() > cap {
            overflow = true;
            data.drain(..data.len() - cap);
        }
    }
    (data, overflow)
}

fn wait(child: &mut Child, ctx: &Ctx, watch: Option<&Path>) -> Result<ExitStatus> {
    let mut checked = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            // Отмена могла прийти одновременно с завершением.
            return if ctx.is_cancelled() { Err(Error::Cancelled) } else { Ok(status) };
        }
        if ctx.is_cancelled() {
            kill(child);
            return Err(Error::Cancelled);
        }
        if let Some(dir) = watch
            && checked.elapsed() > Duration::from_millis(300)
        {
            checked = Instant::now();
            if free_space(dir).is_ok_and(|f| f < MIN_FREE) {
                kill(child);
                return Err(Error::Failed("на диске заканчивается место, остановлено".into()));
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn kill(child: &mut Child) {
    let group = Pid::from_raw(child.id() as i32);
    if let Some(group) = group {
        let _ = kill_process_group(group, Signal::TERM);
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if let Some(group) = group {
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_survives_long_digit_runs() {
        let ctx = Ctx::default();
        let text = b"Size: 99999999999999999999\r 42% 3 - file";
        drain(text.as_slice(), TAIL_CAP, Some(&ctx));
        assert_eq!(ctx.percent(), 42);
    }
}

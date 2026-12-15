//! Use the platform's time-zone database at the timestamp being recorded.
//! Only numeric UNIX seconds are passed to the platform helper.
use super::*;
use std::process::Command;
use std::sync::Mutex;

pub(super) fn local_offset(timestamp: i64) -> Result<String> {
    static LAST: Mutex<Option<(i64, String)>> = Mutex::new(None);
    let mut cache = LAST
        .lock()
        .map_err(|_| anyhow::anyhow!("clock unavailable"))?;
    if let Some((t, offset)) = cache.as_ref()
        && *t == timestamp
    {
        return Ok(offset.clone());
    }
    let offset = platform_offset(timestamp)?;
    let digits = offset.as_bytes();
    ensure!(
        digits.len() == 5
            && matches!(digits[0], b'+' | b'-')
            && digits[1..].iter().all(u8::is_ascii_digit)
            && digits[1..3] < b"24"[..]
            && digits[3..] < b"60"[..],
        "invalid local offset"
    );
    *cache = Some((timestamp, offset.clone()));
    Ok(offset)
}

fn query(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().context("cannot query the local time zone")?;
    ensure!(out.status.success(), "unable to determine local UTC offset");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

#[cfg(windows)]
fn platform_offset(timestamp: i64) -> Result<String> {
    let root = std::env::var_os("SystemRoot").context("SystemRoot missing")?;
    let helper = PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = format!(
        "[int][TimeZoneInfo]::Local.GetUtcOffset([DateTimeOffset]::FromUnixTimeSeconds({timestamp})).TotalMinutes"
    );
    let minutes: i32 = query(Command::new(helper).args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &script,
    ]))?
    .parse()?;
    let sign = if minutes < 0 { '-' } else { '+' };
    let n = minutes.unsigned_abs();
    Ok(format!("{sign}{:02}{:02}", n / 60, n % 60))
}

#[cfg(not(windows))]
fn platform_offset(timestamp: i64) -> Result<String> {
    let mut cmd = Command::new("date");
    #[cfg(target_os = "linux")]
    cmd.args(["-d", &format!("@{timestamp}")]);
    #[cfg(not(target_os = "linux"))]
    cmd.args(["-r", &timestamp.to_string()]);
    query(cmd.arg("+%z"))
}

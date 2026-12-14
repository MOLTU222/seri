//! B.9 framing. Local peers and SSH peers use exactly the same byte stream.
use std::{
    env, fs,
    io::{BufReader, BufWriter, Read, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::{codec, object};

const MESSAGE_LIMIT: u32 = 64 * 1024 * 1024;

pub(super) fn write_frame(out: &mut impl Write, data: &[u8]) -> Result<()> {
    let n = u32::try_from(data.len()).context("frame too large for seri v1")?;
    out.write_all(&n.to_le_bytes())?;
    out.write_all(data)?;
    Ok(())
}

pub(super) fn write_message(out: &mut impl Write, msg: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    ensure!(bytes.len() <= MESSAGE_LIMIT as usize, "message too large");
    write_frame(out, &bytes)?;
    out.flush()?;
    Ok(())
}

fn frame(input: &mut impl Read, limit: u32) -> Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    if input.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut header[1..])?;
    let n = u32::from_le_bytes(header);
    ensure!(n <= limit, "message too large");
    // Do not allocate an attacker-specified size on receipt of a header.
    let mut data = Vec::new();
    input.take(u64::from(n)).read_to_end(&mut data)?;
    ensure!(data.len() == n as usize, "truncated frame");
    Ok(Some(data))
}

pub(super) fn record(input: &mut impl Read) -> Result<Vec<u8>> {
    frame(input, u32::MAX)?.context("missing record")
}

pub(super) fn message(input: &mut impl Read) -> Result<Option<Value>> {
    let Some(bytes) = frame(input, MESSAGE_LIMIT)? else {
        return Ok(None);
    };
    let msg = object::parse_file(&bytes)?;
    ensure!(
        msg.is_object() && serde_json::to_vec(&msg)? == bytes,
        "noncanonical remote message"
    );
    Ok(Some(msg))
}

fn ssh_target(url: &str) -> Result<Option<(&str, &str)>> {
    ensure!(
        !url.is_empty() && !url.contains(['\r', '\n', '\0']),
        "invalid remote URL"
    );
    let (host, path) = if let Some(rest) = url.strip_prefix("ssh://") {
        rest.split_at(rest.find('/').context("SSH path missing")?)
    } else if let Some((host, path)) = url.split_once(':') {
        // C:\dir and C:/dir are local Windows paths, not SSH host names.
        if host.contains(['/', '\\'])
            || (host.len() == 1
                && host.as_bytes()[0].is_ascii_alphabetic()
                && path.starts_with(['/', '\\']))
        {
            return Ok(None);
        }
        (host, path)
    } else {
        return Ok(None);
    };
    ensure!(
        !host.is_empty()
            && !path.is_empty()
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b)),
        "invalid SSH host or path"
    );
    Ok(Some((host, path)))
}

pub(super) fn location(url: &str) -> Result<String> {
    if ssh_target(url)?.is_some() {
        Ok(url.to_owned())
    } else {
        Ok(std::path::absolute(url)?
            .to_str()
            .context("non-UTF-8 path")?
            .to_owned())
    }
}

fn quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

fn ssh_program(setting: &str) -> Result<Command> {
    // B.9 permits whitespace-separated flags. Keep an existing executable
    // path intact (including spaces) and never pass this setting to a shell.
    let mut words = setting.split_whitespace();
    let exe = if Path::new(setting).is_file() {
        words = "".split_whitespace();
        setting
    } else {
        words.next().context("empty SERI_SSH")?
    };
    // Windows cannot directly execute a Unix shebang script. Support sh wrappers
    // selected by the user even when saved with Windows line endings.
    #[cfg(windows)]
    if let Ok(file) = std::fs::File::open(exe) {
        let mut buf = Vec::new();
        file.take(1_048_576).read_to_end(&mut buf)?;
        if buf.starts_with(b"#!/bin/sh") {
            let source = String::from_utf8(buf)?.replace("\r\n", "\n");
            let mut sh = Command::new("sh");
            sh.args(["-c", &source]).arg(exe).args(words);
            return Ok(sh);
        }
    }
    let mut cmd = Command::new(exe);
    cmd.args(words);
    Ok(cmd)
}

fn connect(url: &str) -> Result<Command> {
    if let Some((host, path)) = ssh_target(url)? {
        let mut cmd = ssh_program(&env::var("SERI_SSH").unwrap_or_else(|_| "ssh".into()))?;
        let exe = env::var("SERI_REMOTE_COMMAND").unwrap_or_else(|_| "seri".to_owned());
        let launch = if Path::new(&exe).is_file() {
            #[cfg(windows)]
            let exe = exe.replace('\\', "/");
            quote(&exe)
        } else {
            exe
        };
        cmd.arg(host).arg(format!("{launch} serve {}", quote(path)));
        Ok(cmd)
    } else {
        let mut cmd = Command::new(env::current_exe()?);
        cmd.arg("serve").arg(url);
        Ok(cmd)
    }
}

pub(super) struct Peer {
    out: BufWriter<ChildStdin>,
    input: BufReader<ChildStdout>,
    // Drop the pipe handles before waiting on an interrupted transfer. EOF
    // tells the receiver to roll back an unfinished put.
    child: Reap,
}

struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.wait();
    }
}

impl Peer {
    pub(super) fn open(url: &str) -> Result<Self> {
        let mut child = connect(url)?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("unable to start remote seri")?;
        let out = BufWriter::new(child.stdin.take().context("missing remote stdin")?);
        let input = BufReader::new(child.stdout.take().context("missing remote stdout")?);
        Ok(Self {
            child: Reap(child),
            out,
            input,
        })
    }

    fn response(&mut self) -> Result<Value> {
        let response = message(&mut self.input)?.context("remote closed without a reply")?;
        if let Some(err) = response.get("error") {
            bail!("remote: {err}");
        }
        Ok(response)
    }

    pub(super) fn request(&mut self, msg: Value) -> Result<Value> {
        write_message(&mut self.out, &msg)?;
        self.response()
    }

    pub(super) fn confirm(&mut self, msg: Value) -> Result<()> {
        ensure!(
            self.request(msg)? == json!({"ok":true}),
            "remote refused request"
        );
        Ok(())
    }

    pub(super) fn get(&mut self, id: &str) -> Result<Vec<u8>> {
        write_message(&mut self.out, &json!({"op":"get","ids":[id]}))?;
        let data = record(&mut self.input)?;
        if !data.starts_with(b"SRO1") {
            if let Ok(msg) = object::parse_file(&data) {
                bail!("remote: {}", msg["error"]);
            }
            bail!("invalid response for {id}");
        }
        Ok(data)
    }

    pub(super) fn put(&mut self, dir: &Path, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        write_message(&mut self.out, &json!({"op":"put","n":ids.len()}))?;
        for id in ids {
            let record = fs::read(object::path(dir, id))?;
            codec::dependencies(&record)?;
            write_frame(&mut self.out, &record)?;
        }
        self.out.flush()?;
        ensure!(
            self.response()? == json!({"ok":true}),
            "remote refused objects"
        );
        Ok(())
    }

    pub(super) fn bye(mut self) -> Result<()> {
        self.confirm(json!({"op":"bye"}))?;
        ensure!(
            self.child.0.wait()?.success(),
            "remote exited with an error"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_extra_arguments() -> Result<()> {
        let cmd = ssh_program("ssh  -p 2222\t-T")?;
        assert_eq!(cmd.get_program(), "ssh");
        assert!(cmd.get_args().eq(["-p", "2222", "-T"]));
        assert!(ssh_program("   ").is_err());
        Ok(())
    }

    #[test]
    fn addresses() -> Result<()> {
        assert_eq!(
            ssh_target("ssh://user@nas/home/my song")?,
            Some(("user@nas", "/home/my song"))
        );
        assert_eq!(ssh_target("nas:folder")?, Some(("nas", "folder")));
        assert_eq!(ssh_target("C:\\folder")?, None);
        assert!(ssh_target("-host:folder").is_err());
        assert!(ssh_target("ssh://missing-path").is_err());
        assert_eq!(quote("can't"), "'can'\\''t'");
        Ok(())
    }

    #[test]
    fn frame_limits() {
        assert!(message(&mut &[1, 0, 0][..]).is_err());
        assert!(message(&mut &u32::MAX.to_le_bytes()[..]).is_err());
        assert!(record(&mut &u32::MAX.to_le_bytes()[..]).is_err());
        assert!(message(&mut &[1, 0, 0, 0, b'{'][..]).is_err());
    }
}

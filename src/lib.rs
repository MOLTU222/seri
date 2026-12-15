#![forbid(unsafe_code)]

/// Distinguish the CLI's closed pager from a failure writing to a remote.
#[derive(Debug)]
pub struct ClosedOutput;

impl std::fmt::Display for ClosedOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("output pipe closed")
    }
}

pub fn output(result: std::io::Result<()>) -> anyhow::Result<()> {
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            Err(anyhow::Error::new(e).context(ClosedOutput))
        }
        other => Ok(other?),
    }
}

// Propagate stdout failures so the CLI can handle a closed pipe without a
// panic. Logging through a pipe must still run destructors on the way out.
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        $crate::output(writeln!(std::io::stdout().lock(), $($arg)*))?
    }};
}

pub mod audio;
pub mod codec;
pub mod object;
pub mod remote;
pub mod repo;

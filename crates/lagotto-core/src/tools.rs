//! Programmi esterni collaudati usati da Lagotto.

use crate::diag::LagottoError;
use std::path::PathBuf;

/// Programmi richiesti e il pacchetto che li contiene (nomi Fedora / Debian).
pub const REQUIRED: &[(&str, &str)] = &[
    ("fls", "sleuthkit"),
    ("icat", "sleuthkit"),
    ("photorec", "testdisk"),
    ("lsblk", "util-linux"),
];

/// Programmi facoltativi: migliorano il risultato ma non sono indispensabili.
pub const OPTIONAL: &[(&str, &str)] = &[
    ("exiftool", "perl-Image-ExifTool / libimage-exiftool-perl"),
    ("smartctl", "smartmontools"),
];

pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

pub fn require(name: &str) -> Result<PathBuf, LagottoError> {
    which(name).ok_or_else(|| LagottoError::MissingTool(name.to_string()))
}

/// Elenco dei programmi mancanti tra quelli richiesti.
pub fn missing_required() -> Vec<(&'static str, &'static str)> {
    REQUIRED
        .iter()
        .copied()
        .filter(|(n, _)| which(n).is_none())
        .collect()
}

/// Uscita di un programma che si può fermare a metà.
pub struct Captured {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Esegue `cmd` e ne raccoglie l'uscita; se `stop()` diventa vero, lo ferma
/// subito e restituisce `Stopped`.
pub fn capture_stoppable(
    mut cmd: std::process::Command,
    name: &str,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Captured, LagottoError> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| LagottoError::ToolFailed {
            tool: name.into(),
            detail: e.to_string(),
        })?;
    // Le uscite si leggono a parte, se no un'uscita lunga blocca il programma.
    let mut so = child.stdout.take().expect("stdout");
    let mut se = child.stderr.take().expect("stderr");
    let t_out = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = so.read_to_end(&mut v);
        v
    });
    let t_err = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = se.read_to_end(&mut v);
        v
    });
    let status = loop {
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = t_out.join();
            let _ = t_err.join();
            return Err(LagottoError::Stopped);
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => {
                return Err(LagottoError::ToolFailed {
                    tool: name.into(),
                    detail: e.to_string(),
                })
            }
        }
    };
    Ok(Captured {
        success: status.success(),
        stdout: String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned(),
        stderr: String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stoppable() {
        // Un programma lento si ferma subito quando lo si chiede.
        let t0 = std::time::Instant::now();
        let mut c = std::process::Command::new("sleep");
        c.arg("30");
        let mut calls = 0;
        let r = capture_stoppable(c, "sleep", &mut || {
            calls += 1;
            calls > 3
        });
        assert!(matches!(r, Err(LagottoError::Stopped)));
        assert!(t0.elapsed().as_secs() < 5);
        // E uno veloce restituisce la sua uscita.
        let mut c = std::process::Command::new("echo");
        c.arg("ciao");
        let r = capture_stoppable(c, "echo", &mut || false).unwrap();
        assert!(r.success);
        assert_eq!(r.stdout.trim(), "ciao");
    }
}

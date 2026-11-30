//! Il piccolo programma con i permessi di amministratore (`lagotto-helper`)
//! e il modo di parlarci. L'interfaccia gira come utente normale; solo
//! l'helper legge i dischi, e solo in lettura.
//!
//! Protocollo: una richiesta JSON per riga sullo standard input.
//! Risposta: una riga JSON; per `cat`, dopo la riga arrivano blocchi
//! "4 byte di lunghezza (big endian) + dati", chiusi da un blocco di
//! lunghezza 0 e da una riga JSON finale.

use crate::diag::LagottoError;
use crate::scan::{Reader, Target};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Request {
    List {
        path: PathBuf,
        offset: Option<u64>,
    },
    Mmls {
        path: PathBuf,
    },
    Cat {
        path: PathBuf,
        offset: Option<u64>,
        inode: String,
    },
    CarveStart {
        path: PathBuf,
        out: PathBuf,
        freespace: bool,
    },
    CarveStatus,
    CarvePause,
    CarveResume,
    CarveStop,
    /// Ferma subito la lettura in corso (`list`). Non ha risposta.
    Cancel,
    /// Salute del disco (smartctl, in JSON).
    Smart {
        path: PathBuf,
    },
    /// Rimonta in sola lettura le partizioni montate del disco (mai quello del sistema).
    Protect {
        path: PathBuf,
    },
    /// Rimette in scrittura ciò che `protect` aveva messo in sola lettura.
    Unprotect,
    /// Nelle istantanee del sistema: i file della cartella personale che oggi mancano.
    SnapList,
    /// Legge un file dentro un'istantanea (stessi blocchi di `cat`).
    ReadSnap {
        path: PathBuf,
    },
    Quit,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub data: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub carve: Option<crate::carve::CarveStatus>,
}

pub fn error_from_code(code: &str, data: &str) -> LagottoError {
    match code {
        "L101" => LagottoError::MissingTool(data.into()),
        "L104" => LagottoError::SourceUnreadable(data.into()),
        "L105" => LagottoError::UnknownFilesystem,
        "L107" => LagottoError::NotAuthorized,
        "L108" => LagottoError::BadDestination(data.into()),
        "L109" => LagottoError::Stopped,
        _ => LagottoError::ToolFailed {
            tool: "lagotto-helper".into(),
            detail: data.into(),
        },
    }
}

/// Client: avvia l'helper con `pkexec` (la finestra della password del sistema)
/// e gli passa le richieste. Una sola password per tutta la sessione.
pub struct HelperReader {
    /// Le risposte (e il processo). Chi la tiene aspetta una risposta.
    inner: Mutex<(Child, BufReader<ChildStdout>)>,
    /// Le richieste: separata, così `cancel` passa anche mentre si aspetta.
    input: Mutex<ChildStdin>,
}

/// Come va la protezione del disco in sola lettura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    /// Rimontate in sola lettura tante partizioni.
    Done(usize),
    /// Niente di montato: il sistema non ci scrive comunque.
    NotMounted,
    /// È il disco del sistema: non si può.
    SystemDisk,
    /// Il sistema non ha voluto (file aperti in scrittura).
    Busy,
}

impl HelperReader {
    /// `helper`: percorso assoluto di `lagotto-helper`.
    pub fn start(helper: &Path) -> Result<HelperReader, LagottoError> {
        let mut child = Command::new("pkexec")
            .arg(helper)
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| LagottoError::MissingTool("pkexec".into()))?;
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let me = HelperReader {
            inner: Mutex::new((child, stdout)),
            input: Mutex::new(stdin),
        };
        // La prima risposta arriva dopo la password: se manca, l'utente ha annullato.
        let mut g = me.inner.lock().unwrap();
        let mut line = String::new();
        if g.1.read_line(&mut line).unwrap_or(0) == 0 || !line.contains("\"ok\":true") {
            return Err(LagottoError::NotAuthorized);
        }
        drop(g);
        Ok(me)
    }

    /// Percorso di `lagotto-helper` accanto al programma in esecuzione.
    /// Prima accanto al programma (cartella di sviluppo), poi `/usr/libexec`
    /// (pacchetti installati, con la regola polkit dedicata).
    pub fn default_path() -> Option<PathBuf> {
        let mut candidates = vec![
            PathBuf::from("/usr/libexec/lagotto-helper"),
            PathBuf::from("/usr/lib/lagotto/lagotto-helper"),
        ];
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|p| p.to_path_buf()))
        {
            candidates.insert(0, dir.join("lagotto-helper"));
        }
        candidates.into_iter().find(|p| p.is_file())
    }

    fn send(&self, req: &Request) -> Result<(), LagottoError> {
        let mut i = self.input.lock().unwrap();
        writeln!(i, "{}", serde_json::to_string(req).unwrap())
            .map_err(|_| LagottoError::NotAuthorized)?;
        i.flush().map_err(|_| LagottoError::NotAuthorized)
    }

    fn request(&self, req: &Request) -> Result<Reply, LagottoError> {
        let mut g = self.inner.lock().unwrap();
        self.send(req)?;
        let mut resp = String::new();
        if g.1.read_line(&mut resp).unwrap_or(0) == 0 {
            return Err(LagottoError::NotAuthorized);
        }
        let r: Reply = serde_json::from_str(&resp).map_err(|e| LagottoError::ToolFailed {
            tool: "lagotto-helper".into(),
            detail: e.to_string(),
        })?;
        if !r.ok {
            return Err(error_from_code(&r.code, &r.data));
        }
        Ok(r)
    }

    /// Avvia la ricerca senza nomi nell'helper; restituisce il lavoro da seguire.
    pub fn carve_start(
        self: &std::sync::Arc<Self>,
        path: &Path,
        out: &Path,
        freespace: bool,
    ) -> Result<HelperCarve, LagottoError> {
        self.request(&Request::CarveStart {
            path: path.into(),
            out: out.into(),
            freespace,
        })?;
        Ok(HelperCarve {
            helper: self.clone(),
        })
    }
}

/// Ricerca senza nomi che gira dentro l'helper (con i permessi di amministratore).
pub struct HelperCarve {
    helper: std::sync::Arc<HelperReader>,
}

impl crate::carve::CarveJob for HelperCarve {
    fn status(&self) -> Result<crate::carve::CarveStatus, LagottoError> {
        Ok(self
            .helper
            .request(&Request::CarveStatus)?
            .carve
            .unwrap_or_default())
    }
    fn pause(&self) -> Result<(), LagottoError> {
        self.helper.request(&Request::CarvePause).map(|_| ())
    }
    fn resume(&self) -> Result<(), LagottoError> {
        self.helper.request(&Request::CarveResume).map(|_| ())
    }
    fn stop(&self) -> Result<(), LagottoError> {
        self.helper.request(&Request::CarveStop).map(|_| ())
    }
}

impl Drop for HelperReader {
    fn drop(&mut self) {
        // L'helper alla chiusura rimette anche il disco in scrittura.
        let _ = self.send(&Request::Quit);
        if let Ok(mut g) = self.inner.lock() {
            let _ = g.0.wait();
        }
    }
}

impl Reader for HelperReader {
    fn list_deleted(&self, t: &Target) -> Result<String, LagottoError> {
        Ok(self
            .request(&Request::List {
                path: t.path.clone(),
                offset: t.offset,
            })?
            .data)
    }
    fn partitions(&self, path: &Path) -> Result<String, LagottoError> {
        Ok(self.request(&Request::Mmls { path: path.into() })?.data)
    }
    fn cat(&self, t: &Target, inode: &str, out: &mut dyn Write) -> Result<u64, LagottoError> {
        self.stream(
            &Request::Cat {
                path: t.path.clone(),
                offset: t.offset,
                inode: inode.into(),
            },
            out,
        )
    }
    fn cancel(&self) {
        let _ = self.send(&Request::Cancel);
    }
    fn read_protected(&self, path: &Path, out: &mut dyn Write) -> Result<u64, LagottoError> {
        self.stream(&Request::ReadSnap { path: path.into() }, out)
    }
}

impl HelperReader {
    /// Una richiesta che risponde con blocchi di dati (`cat`, `readsnap`).
    fn stream(&self, req: &Request, out: &mut dyn Write) -> Result<u64, LagottoError> {
        let mut g = self.inner.lock().unwrap();
        self.send(req)?;
        let mut head = String::new();
        g.1.read_line(&mut head)
            .map_err(|_| LagottoError::NotAuthorized)?;
        let r: Reply = serde_json::from_str(&head).unwrap_or_default();
        if !r.ok {
            return Err(error_from_code(&r.code, &r.data));
        }
        let mut total = 0u64;
        loop {
            let mut len = [0u8; 4];
            g.1.read_exact(&mut len)
                .map_err(|_| LagottoError::NotAuthorized)?;
            let n = u32::from_be_bytes(len) as usize;
            if n == 0 {
                break;
            }
            let mut buf = vec![0u8; n];
            g.1.read_exact(&mut buf)
                .map_err(|_| LagottoError::NotAuthorized)?;
            out.write_all(&buf)
                .map_err(|e| LagottoError::BadDestination(e.to_string()))?;
            total += n as u64;
        }
        let mut tail = String::new();
        g.1.read_line(&mut tail).ok();
        let r: Reply = serde_json::from_str(&tail).unwrap_or_default();
        if !r.ok {
            return Err(error_from_code(&r.code, &r.data));
        }
        Ok(total)
    }

    /// Salute del disco. `Unknown` se il disco non la dice (o manca smartctl).
    pub fn health(&self, path: &Path) -> crate::health::Health {
        self.request(&Request::Smart { path: path.into() })
            .map(|r| crate::health::parse_smart(&r.data))
            .unwrap_or(crate::health::Health::Unknown)
    }

    /// Mette il disco in sola lettura finché Lagotto lavora.
    pub fn protect(&self, path: &Path) -> Protection {
        match self.request(&Request::Protect { path: path.into() }) {
            Ok(r) if r.data == "system" => Protection::SystemDisk,
            Ok(r) if r.count == 0 => Protection::NotMounted,
            Ok(r) => Protection::Done(r.count),
            Err(_) => Protection::Busy,
        }
    }

    /// Rimette il disco com'era.
    pub fn unprotect(&self) {
        let _ = self.request(&Request::Unprotect);
    }

    /// File della cartella personale che sono solo più nelle istantanee.
    pub fn snapshot_files(&self, first_id: usize) -> Vec<crate::found::FoundFile> {
        self.request(&Request::SnapList)
            .map(|r| crate::easy::parse_snapshot_list(&r.data, first_id))
            .unwrap_or_default()
    }
}

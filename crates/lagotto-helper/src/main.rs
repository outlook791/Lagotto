//! lagotto-helper: avviato da Lagotto con `pkexec`, legge i dischi.
//!
//! Sicurezza:
//! - accetta solo dispositivi a blocchi (/dev/…), mai file qualsiasi;
//! - esegue solo programmi che leggono (fls, mmls, icat) e PhotoRec, che
//!   scrive solo nella cartella indicata, poi ridà quei file all'utente;
//! - non apre mai un disco in scrittura;
//! - può rimontare in sola lettura le chiavette e i dischi esterni mentre
//!   Lagotto lavora (mai il disco del sistema), e li rimette com'erano alla fine;
//! - nelle istantanee legge solo la cartella personale di chi l'ha chiamato.

use lagotto_core::helper::{Reply, Request};
use lagotto_core::scan::{fls_args, icat_args, Target};
use lagotto_core::LagottoError;
use std::collections::VecDeque;
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};

/// Programmi cercati solo nelle cartelle di sistema: niente PATH dell'utente.
fn tool(name: &str) -> Result<String, LagottoError> {
    for dir in ["/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/local/bin"] {
        let p = format!("{dir}/{name}");
        if Path::new(&p).is_file() {
            return Ok(p);
        }
    }
    Err(LagottoError::MissingTool(name.into()))
}

fn check_device(p: &Path) -> Result<(), LagottoError> {
    let ok = p.starts_with("/dev/")
        && std::fs::metadata(p)
            .map(|m| m.file_type().is_block_device())
            .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(LagottoError::SourceUnreadable(p.display().to_string()))
    }
}

fn caller() -> Option<(u32, u32, std::path::PathBuf)> {
    let uid: u32 = std::env::var("PKEXEC_UID").ok()?.parse().ok()?;
    // Gruppo principale e cartella personale dell'utente, da /etc/passwd.
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|l| {
        let c: Vec<&str> = l.split(':').collect();
        if c.len() > 5 && c[2] == uid.to_string() {
            Some((uid, c[3].parse().ok()?, std::path::PathBuf::from(c[5])))
        } else {
            None
        }
    })
}

fn caller_ids() -> Option<(u32, u32)> {
    caller().map(|(u, g, _)| (u, g))
}

/// I punti di montaggio delle partizioni di un disco (lsblk).
fn mountpoints(dev: &Path) -> Vec<String> {
    let Ok(out) = Command::new(tool("lsblk").unwrap_or_else(|_| "lsblk".into()))
        .args(["-J", "-o", "MOUNTPOINTS"])
        .arg(dev)
        .output()
    else {
        return vec![];
    };
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let mut all = vec![];
    fn walk(v: &serde_json::Value, all: &mut Vec<String>) {
        if let Some(m) = v.get("mountpoints").and_then(|m| m.as_array()) {
            all.extend(m.iter().filter_map(|x| x.as_str().map(String::from)));
        }
        for key in ["blockdevices", "children"] {
            if let Some(a) = v.get(key).and_then(|a| a.as_array()) {
                for c in a {
                    walk(c, all);
                }
            }
        }
    }
    walk(&v, &mut all);
    all
}

fn remount(mp: &str, mode: &str) -> bool {
    tool("mount")
        .ok()
        .and_then(|m| {
            Command::new(m)
                .args(["-o", &format!("remount,{mode}"), mp])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok()
        })
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Invia blocchi "lunghezza + dati" da `src`, chiusi da un blocco vuoto.
fn send_chunks(out: &mut impl Write, src: &mut dyn Read) -> bool {
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = match src.read(&mut buf) {
            Ok(n) => n,
            Err(_) => {
                let _ = out.write_all(&0u32.to_be_bytes());
                return false;
            }
        };
        let _ = out.write_all(&(n as u32).to_be_bytes());
        if n == 0 {
            return true;
        }
        let _ = out.write_all(&buf[..n]);
    }
}

/// Esegue un programma; un `cancel` che arriva intanto lo ferma subito.
/// Le altre richieste arrivate nel frattempo restano in coda.
fn capture(
    cmd: &str,
    args: &[String],
    rx: &Receiver<String>,
    pending: &mut VecDeque<String>,
) -> Result<String, LagottoError> {
    let mut c = Command::new(tool(cmd)?);
    c.args(args);
    let mut stop = || {
        while let Ok(line) = rx.try_recv() {
            if matches!(serde_json::from_str(&line), Ok(Request::Cancel)) {
                return true;
            }
            pending.push_back(line);
        }
        false
    };
    let out = lagotto_core::tools::capture_stoppable(c, cmd, &mut stop)?;
    if !out.success {
        return Err(lagotto_core::scan::tool_error(cmd, out.stderr.trim()));
    }
    Ok(out.stdout)
}

fn reply(out: &mut impl Write, r: Result<Reply, LagottoError>) {
    let r = r.unwrap_or_else(|e| Reply {
        ok: false,
        code: e.code().into(),
        data: e.to_string(),
        ..Default::default()
    });
    let _ = writeln!(out, "{}", serde_json::to_string(&r).unwrap());
    let _ = out.flush();
}

fn chown_tree(dir: &Path, uid: u32, gid: u32) {
    let _ = std::os::unix::fs::chown(dir, Some(uid), Some(gid));
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                chown_tree(&p, uid, gid);
            } else {
                let _ = std::os::unix::fs::chown(&p, Some(uid), Some(gid));
            }
        }
    }
}

fn serve() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    reply(
        &mut out,
        Ok(Reply {
            ok: true,
            data: "lagotto-helper".into(),
            ..Default::default()
        }),
    );
    // Le richieste arrivano da un filo a parte, così un "cancel" passa anche
    // mentre un programma lavora.
    let (tx, rx) = channel::<String>();
    std::thread::spawn(move || {
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut pending: VecDeque<String> = VecDeque::new();
    // La ricerca senza nomi in corso, con l'utente a cui restituire i file.
    let mut job: Option<(lagotto_core::carve::ChildCarve, u32, u32)> = None;
    // Punti di montaggio messi in sola lettura da rimettere com'erano.
    let mut protected: Vec<String> = vec![];
    loop {
        let line = match pending.pop_front() {
            Some(l) => l,
            None => match rx.recv() {
                Ok(l) => l,
                Err(_) => break,
            },
        };
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                reply(
                    &mut out,
                    Err(LagottoError::ToolFailed {
                        tool: "request".into(),
                        detail: e.to_string(),
                    }),
                );
                continue;
            }
        };
        match req {
            Request::Cancel => {} // niente in corso: non c'è niente da fermare
            Request::Smart { path } => {
                let r = check_device(&path).and_then(|_| {
                    let dev = path.display().to_string();
                    // smartctl esce con codici diversi da 0 anche quando risponde: conta il JSON.
                    let out = Command::new(tool("smartctl")?)
                        .args(lagotto_core::health::smartctl_args(&dev))
                        .stdin(Stdio::null())
                        .stderr(Stdio::null())
                        .output()
                        .map_err(|e| LagottoError::ToolFailed {
                            tool: "smartctl".into(),
                            detail: e.to_string(),
                        })?;
                    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                });
                reply(
                    &mut out,
                    r.map(|data| Reply {
                        ok: true,
                        data,
                        ..Default::default()
                    }),
                );
            }
            Request::Protect { path } => {
                use lagotto_core::protect::{plan, Plan};
                let r = check_device(&path).map(|_| {
                    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
                    match plan(&mountpoints(&path), &mounts) {
                        Plan::SystemDisk => Reply {
                            ok: true,
                            data: "system".into(),
                            ..Default::default()
                        },
                        Plan::Nothing => Reply {
                            ok: true,
                            ..Default::default()
                        },
                        Plan::Remount(mps) => {
                            let mut n = 0;
                            let mut busy = false;
                            for mp in mps {
                                if remount(&mp, "ro") {
                                    protected.push(mp);
                                    n += 1;
                                } else {
                                    busy = true;
                                }
                            }
                            Reply {
                                ok: !busy || n > 0,
                                count: n,
                                code: if busy { "L106".into() } else { String::new() },
                                data: if busy { "busy".into() } else { String::new() },
                                ..Default::default()
                            }
                        }
                    }
                });
                reply(&mut out, r);
            }
            Request::Unprotect => {
                for mp in protected.drain(..) {
                    remount(&mp, "rw");
                }
                reply(
                    &mut out,
                    Ok(Reply {
                        ok: true,
                        ..Default::default()
                    }),
                );
            }
            Request::SnapList => {
                let r = caller()
                    .ok_or(LagottoError::NotAuthorized)
                    .map(|(_, _, home)| {
                        let homes = lagotto_core::easy::snapshot_homes(&home);
                        lagotto_core::easy::list_snapshot_files(&homes, &home)
                    });
                reply(
                    &mut out,
                    r.map(|data| Reply {
                        ok: true,
                        data,
                        ..Default::default()
                    }),
                );
            }
            Request::ReadSnap { path } => {
                let file = caller()
                    .ok_or(LagottoError::NotAuthorized)
                    .and_then(|(_, _, home)| {
                        if lagotto_core::easy::inside_snapshot(&path, &home) {
                            std::fs::File::open(&path).map_err(|_| {
                                LagottoError::SourceUnreadable(path.display().to_string())
                            })
                        } else {
                            Err(LagottoError::SourceUnreadable(path.display().to_string()))
                        }
                    });
                match file {
                    Err(e) => reply(&mut out, Err(e)),
                    Ok(mut f) => {
                        reply(
                            &mut out,
                            Ok(Reply {
                                ok: true,
                                ..Default::default()
                            }),
                        );
                        let ok = send_chunks(&mut out, &mut f);
                        reply(
                            &mut out,
                            if ok {
                                Ok(Reply {
                                    ok: true,
                                    ..Default::default()
                                })
                            } else {
                                Err(LagottoError::SourceUnreadable(path.display().to_string()))
                            },
                        );
                    }
                }
            }
            Request::Quit => {
                if let Some((j, uid, gid)) = &job {
                    use lagotto_core::carve::CarveJob;
                    let _ = j.stop();
                    chown_tree(j.out(), *uid, *gid);
                }
                break;
            }
            Request::List { path, offset } => {
                let r = check_device(&path).and_then(|_| {
                    let t = Target {
                        path,
                        offset,
                        label: String::new(),
                    };
                    capture("fls", &fls_args(&t), &rx, &mut pending)
                });
                reply(
                    &mut out,
                    r.map(|data| Reply {
                        ok: true,
                        data,
                        ..Default::default()
                    }),
                );
            }
            Request::Mmls { path } => {
                let r = check_device(&path).and_then(|_| {
                    capture("mmls", &[path.display().to_string()], &rx, &mut pending)
                });
                reply(
                    &mut out,
                    r.map(|data| Reply {
                        ok: true,
                        data,
                        ..Default::default()
                    }),
                );
            }
            Request::Cat {
                path,
                offset,
                inode,
            } => {
                if let Err(e) = check_device(&path).and_then(|_| {
                    if inode.chars().all(|c| c.is_ascii_digit() || c == '-') {
                        Ok(())
                    } else {
                        Err(LagottoError::SourceUnreadable(inode.clone()))
                    }
                }) {
                    reply(&mut out, Err(e));
                    continue;
                }
                let t = Target {
                    path,
                    offset,
                    label: String::new(),
                };
                let child = tool("icat").and_then(|icat| {
                    Command::new(icat)
                        .args(icat_args(&t, &inode))
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .map_err(|e| LagottoError::ToolFailed {
                            tool: "icat".into(),
                            detail: e.to_string(),
                        })
                });
                let mut child = match child {
                    Ok(c) => c,
                    Err(e) => {
                        reply(&mut out, Err(e));
                        continue;
                    }
                };
                reply(
                    &mut out,
                    Ok(Reply {
                        ok: true,
                        ..Default::default()
                    }),
                );
                let mut so = child.stdout.take().unwrap();
                send_chunks(&mut out, &mut so);
                let ok = child.wait().map(|s| s.success()).unwrap_or(false);
                reply(
                    &mut out,
                    if ok {
                        Ok(Reply {
                            ok: true,
                            ..Default::default()
                        })
                    } else {
                        Err(LagottoError::ToolFailed {
                            tool: "icat".into(),
                            detail: "read error".into(),
                        })
                    },
                );
            }
            Request::CarveStart {
                path,
                out: dir,
                freespace,
            } => {
                let r = (|| {
                    check_device(&path)?;
                    if job
                        .as_ref()
                        .map(|(j, ..)| j.poll().running)
                        .unwrap_or(false)
                    {
                        return Err(LagottoError::ToolFailed {
                            tool: "photorec".into(),
                            detail: "already running".into(),
                        });
                    }
                    let (uid, gid) = caller_ids().ok_or(LagottoError::NotAuthorized)?;
                    // La cartella deve esistere ed essere dell'utente che ha chiesto.
                    let m = std::fs::metadata(&dir)
                        .map_err(|_| LagottoError::BadDestination(dir.display().to_string()))?;
                    if !m.is_dir() || m.uid() != uid {
                        return Err(LagottoError::BadDestination(dir.display().to_string()));
                    }
                    let child = lagotto_core::carve::spawn(
                        Path::new(&tool("photorec")?),
                        &path,
                        &dir,
                        freespace,
                    )?;
                    job = Some((
                        lagotto_core::carve::ChildCarve::new(child, dir.clone()),
                        uid,
                        gid,
                    ));
                    Ok(())
                })();
                reply(
                    &mut out,
                    r.map(|_| Reply {
                        ok: true,
                        ..Default::default()
                    }),
                );
            }
            Request::CarveStatus => {
                let r = match &job {
                    Some((j, uid, gid)) => {
                        let st = j.poll();
                        // I file ricostruiti tornano all'utente man mano.
                        chown_tree(j.out(), *uid, *gid);
                        Ok(Reply {
                            ok: true,
                            carve: Some(st),
                            ..Default::default()
                        })
                    }
                    None => Err(LagottoError::ToolFailed {
                        tool: "photorec".into(),
                        detail: "not running".into(),
                    }),
                };
                reply(&mut out, r);
            }
            Request::CarvePause | Request::CarveResume | Request::CarveStop => {
                use lagotto_core::carve::CarveJob;
                let r = match &job {
                    Some((j, uid, gid)) => {
                        let res = match req {
                            Request::CarvePause => j.pause(),
                            Request::CarveResume => j.resume(),
                            _ => j.stop(),
                        };
                        chown_tree(j.out(), *uid, *gid);
                        res.map(|_| Reply {
                            ok: true,
                            ..Default::default()
                        })
                    }
                    None => Err(LagottoError::ToolFailed {
                        tool: "photorec".into(),
                        detail: "not running".into(),
                    }),
                };
                reply(&mut out, r);
            }
        }
    }
    // Il disco torna com'era, anche se Lagotto si è chiuso all'improvviso.
    for mp in protected.drain(..) {
        remount(&mp, "rw");
    }
    // Lagotto chiuso all'improvviso: niente PhotoRec orfano come amministratore.
    if let Some((j, uid, gid)) = &job {
        use lagotto_core::carve::CarveJob;
        if j.poll().running {
            let _ = j.stop();
        }
        chown_tree(j.out(), *uid, *gid);
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        _ => {
            eprintln!("lagotto-helper is started by Lagotto (pkexec lagotto-helper serve).");
            std::process::exit(2);
        }
    }
}

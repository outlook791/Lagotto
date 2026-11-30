//! I posti facili: prima di leggere il disco a basso livello si guarda dove i
//! file cancellati sono spesso ancora interi, con il loro nome.
//! - il Cestino (quello della cartella personale e quelli delle chiavette,
//!   `.Trash-<uid>` e `.Trash/<uid>`), che si legge senza password;
//! - le istantanee del sistema (Snapper, Timeshift): si leggono con l'helper,
//!   e contano solo i file che oggi non ci sono più.

use crate::found::{FileKind, FileState, FoundFile, Origin};
use crate::Disk;
use std::path::{Path, PathBuf};

/// Quanti elementi guardare al massimo in un posto (per non metterci ore).
const LIMIT: usize = 300_000;

/// L'utente che usa Lagotto (numero).
pub fn my_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

/// La cartella personale dell'utente.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// La cartella personale sta su questo disco (allora contano il suo Cestino e le istantanee).
pub fn home_on_disk(disk: &Disk, home: &Path) -> bool {
    if disk.kind == crate::DiskKind::Image {
        return false;
    }
    crate::recover::device_of(home)
        .and_then(|d| crate::recover::physical_disk(&d))
        .map(|p| Path::new(&p) == disk.path)
        .unwrap_or(false)
}

/// Decodifica `%20` e simili nei percorsi del Cestino.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Il percorso originale scritto in un file `.trashinfo`.
pub fn trashinfo_path(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("Path="))
        .map(percent_decode)
}

/// Le cartelle Cestino che stanno sul disco scelto.
/// `home_on_disk`: la cartella personale sta su questo disco.
pub fn trash_dirs(
    disk: &Disk,
    home: &Path,
    uid: u32,
    home_on_disk: bool,
) -> Vec<(PathBuf, PathBuf)> {
    // (cartella del Cestino, radice a cui si riferiscono i percorsi relativi)
    let mut out = vec![];
    if home_on_disk {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        out.push((data.join("Trash"), PathBuf::from("/")));
    }
    for p in &disk.partitions {
        for mp in &p.mountpoints {
            if mp.is_empty() || mp.starts_with('[') {
                continue;
            }
            let mp = PathBuf::from(mp);
            out.push((mp.join(format!(".Trash-{uid}")), mp.clone()));
            out.push((mp.join(".Trash").join(uid.to_string()), mp.clone()));
        }
    }
    out.retain(|(d, _)| d.join("files").is_dir());
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

fn walk(
    dir: &Path,
    rel: &str,
    seen: &mut usize,
    on: &mut dyn FnMut(&Path, &str, &std::fs::Metadata),
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if *seen >= LIMIT {
            return;
        }
        *seen += 1;
        let Ok(m) = e.metadata() else { continue };
        let ft = std::fs::symlink_metadata(e.path()).map(|m| m.file_type());
        if ft.map(|t| t.is_symlink()).unwrap_or(true) {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let r = format!("{rel}/{name}");
        if m.is_dir() {
            walk(&e.path(), &r, seen, on);
        } else if m.is_file() {
            on(&e.path(), &r, &m);
        }
    }
}

fn mtime(m: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    m.mtime()
}

/// Cosa c'è nel Cestino che sta su questo disco.
/// `path` dei file: relativo alla radice del disco o alla cartella personale
/// ("/Documenti/tesi.docx"), così le cartelle si ricreano uguali.
pub fn find_trash(dirs: &[(PathBuf, PathBuf)], home: &Path, first_id: usize) -> Vec<FoundFile> {
    let mut out: Vec<FoundFile> = vec![];
    let mut seen = 0usize;
    for (trash, root) in dirs {
        let Ok(rd) = std::fs::read_dir(trash.join("files")) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let info =
                std::fs::read_to_string(trash.join("info").join(format!("{name}.trashinfo")))
                    .ok()
                    .and_then(|t| trashinfo_path(&t));
            // Percorso originale: assoluto (Cestino di casa) o relativo alla chiavetta.
            let orig = match info {
                Some(p) if p.starts_with('/') => PathBuf::from(p),
                Some(p) => root.join(p),
                None => root.join(&name),
            };
            let shown = orig
                .strip_prefix(home)
                .or_else(|_| orig.strip_prefix(root))
                .map(|p| format!("/{}", p.display()))
                .unwrap_or_else(|_| orig.display().to_string());
            let path = e.path();
            let Ok(m) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let mut add = |live: &Path, shown: String, m: &std::fs::Metadata| {
                out.push(FoundFile {
                    id: first_id + out.len(),
                    source: String::new(),
                    inode: String::new(),
                    kind: FileKind::from_name(&shown),
                    path: shown,
                    size: m.len(),
                    mtime: mtime(m),
                    state: FileState::Unknown,
                    origin: Origin::Trash,
                    deleted: true,
                    live: Some(live.to_path_buf()),
                });
            };
            if m.is_dir() {
                walk(&path, &shown, &mut seen, &mut |p, r, m| {
                    add(p, r.to_string(), m)
                });
            } else if m.is_file() {
                add(&path, shown, &m);
            }
        }
    }
    out
}

/// Le istantanee che possono contenere la cartella personale, dalla più nuova.
/// Per ognuna: la cartella personale com'era allora.
pub fn snapshot_homes(home: &Path) -> Vec<PathBuf> {
    let rel_root = home.strip_prefix("/").unwrap_or(home).to_path_buf();
    // Dentro le istantanee della sola /home la cartella è "<utente>".
    let rel_home = home.strip_prefix("/home").unwrap_or(home).to_path_buf();
    let mut roots: Vec<(PathBuf, Vec<PathBuf>)> = vec![];
    let globs: [(&str, &str, bool); 4] = [
        ("/home/.snapshots", "snapshot", true),
        ("/.snapshots", "snapshot", false),
        ("/timeshift/snapshots", "localhost", false),
        ("/timeshift-btrfs/snapshots", "@home", true),
    ];
    for (base, inner, home_only) in globs {
        let Ok(rd) = std::fs::read_dir(base) else {
            continue;
        };
        let mut found: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path().join(inner))
            .filter(|p| p.is_dir())
            .collect();
        // Numeri (Snapper) e date (Timeshift) si ordinano bene così: dalla più nuova.
        found.sort_by_key(|p| {
            let n = p
                .parent()
                .and_then(|x| x.file_name())
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_default();
            std::cmp::Reverse((n.len(), n))
        });
        let rel = if home_only { &rel_home } else { &rel_root };
        roots.push((
            PathBuf::from(base),
            found
                .into_iter()
                .map(|p| p.join(rel.strip_prefix("/").unwrap_or(rel)))
                .filter(|p| p.is_dir())
                .collect(),
        ));
    }
    roots.into_iter().flat_map(|(_, v)| v).collect()
}

/// Ci sono istantanee del sistema (anche se non le possiamo leggere senza password).
pub fn snapshots_exist() -> bool {
    [
        "/home/.snapshots",
        "/.snapshots",
        "/timeshift/snapshots",
        "/timeshift-btrfs/snapshots",
    ]
    .iter()
    .any(|p| Path::new(p).is_dir())
}

/// Nelle istantanee: i file della cartella personale che oggi non ci sono più.
/// Una riga per file: `percorso nell'istantanea \t percorso relativo \t dimensione \t data`.
/// Se lo stesso file è in più istantanee, conta la più nuova.
pub fn list_snapshot_files(homes: &[PathBuf], live_home: &Path) -> String {
    let mut seen_rel = std::collections::HashSet::new();
    let mut out = String::new();
    let mut seen = 0usize;
    for h in homes {
        walk(h, "", &mut seen, &mut |p, rel, m| {
            // Le cartelle nascoste di programma (cache, configurazioni) non interessano.
            if rel.split('/').any(|c| c.starts_with('.')) {
                return;
            }
            if live_home.join(rel.trim_start_matches('/')).exists()
                || !seen_rel.insert(rel.to_string())
            {
                return;
            }
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                p.display(),
                rel,
                m.len(),
                mtime(m)
            ));
        });
    }
    out
}

/// Legge le righe di `list_snapshot_files`.
pub fn parse_snapshot_list(text: &str, first_id: usize) -> Vec<FoundFile> {
    let mut out: Vec<FoundFile> = vec![];
    for l in text.lines() {
        let c: Vec<&str> = l.split('\t').collect();
        if c.len() != 4 {
            continue;
        }
        out.push(FoundFile {
            id: first_id + out.len(),
            source: String::new(),
            inode: String::new(),
            kind: FileKind::from_name(c[1]),
            path: c[1].to_string(),
            size: c[2].parse().unwrap_or(0),
            mtime: c[3].parse().unwrap_or(0),
            state: FileState::Unknown,
            origin: Origin::Snapshot,
            deleted: true,
            live: Some(PathBuf::from(c[0])),
        });
    }
    out
}

/// Un percorso sta dentro un'istantanea della cartella personale (controllo dell'helper).
pub fn inside_snapshot(path: &Path, home: &Path) -> bool {
    let Ok(real) = path.canonicalize() else {
        return false;
    };
    snapshot_homes(home).iter().any(|h| {
        h.canonicalize()
            .map(|h| real.starts_with(h))
            .unwrap_or(false)
    }) && real.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trashinfo() {
        let t = "[Trash Info]\nPath=/home/u/Documenti/la%20tesi.docx\nDeletionDate=2026-11-01T10:00:00\n";
        assert_eq!(trashinfo_path(t).unwrap(), "/home/u/Documenti/la tesi.docx");
        assert_eq!(trashinfo_path("Path=DCIM/a%2").unwrap(), "DCIM/a%2");
    }

    #[test]
    fn trash_and_snapshot_lists() {
        let base = std::env::temp_dir().join(format!("lagotto-easy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home/u");
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir_all(trash.join("files/Foto")).unwrap();
        std::fs::create_dir_all(trash.join("info")).unwrap();
        std::fs::write(trash.join("files/tesi.docx"), b"tesi").unwrap();
        std::fs::write(trash.join("files/Foto/a.jpg"), b"jpg").unwrap();
        std::fs::write(
            trash.join("info/tesi.docx.trashinfo"),
            format!(
                "[Trash Info]\nPath={}/Documenti/tesi.docx\n",
                home.display()
            ),
        )
        .unwrap();
        let files = find_trash(&[(trash.clone(), PathBuf::from("/"))], &home, 0);
        let mut paths: Vec<_> = files.iter().map(|f| f.path.clone()).collect();
        paths.sort();
        assert_eq!(paths, vec!["/Documenti/tesi.docx", "/Foto/a.jpg"]);
        assert!(files
            .iter()
            .all(|f| f.origin == Origin::Trash && f.live.is_some()));

        // Istantanea: c'è un file che oggi manca e uno che c'è ancora.
        let snap = base.join("snap/u");
        std::fs::create_dir_all(snap.join("Musica")).unwrap();
        std::fs::create_dir_all(snap.join(".cache")).unwrap();
        std::fs::write(snap.join("Musica/canzone.flac"), b"x").unwrap();
        std::fs::write(snap.join("ancora.txt"), b"x").unwrap();
        std::fs::write(snap.join(".cache/x"), b"x").unwrap();
        std::fs::write(home.join("ancora.txt"), b"x").unwrap();
        let text = list_snapshot_files(std::slice::from_ref(&snap), &home);
        let found = parse_snapshot_list(&text, 5);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "/Musica/canzone.flac");
        assert_eq!(found[0].id, 5);
        assert_eq!(found[0].kind, FileKind::Music);
        let _ = std::fs::remove_dir_all(&base);
    }
}

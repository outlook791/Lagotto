//! Mettere in sola lettura il disco da cui si recupera, mentre Lagotto lavora,
//! così il sistema non ci scrive sopra da solo (miniature, indici, Cestino).
//! Mai per il disco del sistema: lì si avvisa e basta.

/// Punti di montaggio che non si toccano mai.
const SYSTEM: &[&str] = &[
    "/",
    "/boot",
    "/boot/efi",
    "/efi",
    "/home",
    "/usr",
    "/var",
    "/tmp",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Nessuna partizione montata: niente da fare, il sistema non ci scrive.
    Nothing,
    /// Questi punti di montaggio vanno rimontati in sola lettura.
    Remount(Vec<String>),
    /// È il disco del sistema: non si può.
    SystemDisk,
}

/// Decide cosa fare dai punti di montaggio delle partizioni del disco
/// e da `/proc/mounts` (per sapere quali sono già in sola lettura).
pub fn plan(mountpoints: &[String], proc_mounts: &str) -> Plan {
    let mps: Vec<&String> = mountpoints.iter().filter(|m| !m.is_empty()).collect();
    if mps
        .iter()
        .any(|m| m.starts_with('[') || SYSTEM.contains(&m.as_str()))
    {
        return Plan::SystemDisk;
    }
    let rw: Vec<String> = mps
        .into_iter()
        .filter(|m| {
            proc_mounts.lines().any(|l| {
                let c: Vec<&str> = l.split_whitespace().collect();
                c.len() > 3 && unescape(c[1]) == **m && c[3].split(',').any(|o| o == "rw")
            })
        })
        .cloned()
        .collect();
    if rw.is_empty() {
        Plan::Nothing
    } else {
        Plan::Remount(rw)
    }
}

/// In /proc/mounts gli spazi sono scritti come `\040`.
fn unescape(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\134", "\\")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plans() {
        let mounts = "/dev/sdb1 /run/media/u/FOTO\\040SD vfat rw,nosuid 0 0\n/dev/sdc1 /run/media/u/CD iso9660 ro 0 0\n";
        assert_eq!(plan(&[], mounts), Plan::Nothing);
        assert_eq!(
            plan(&["/run/media/u/FOTO SD".into()], mounts),
            Plan::Remount(vec!["/run/media/u/FOTO SD".into()])
        );
        assert_eq!(plan(&["/run/media/u/CD".into()], mounts), Plan::Nothing);
        assert_eq!(
            plan(&["/".into(), "/boot".into()], mounts),
            Plan::SystemDisk
        );
        assert_eq!(plan(&["[SWAP]".into()], mounts), Plan::SystemDisk);
    }
}

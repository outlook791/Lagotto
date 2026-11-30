//! Salute del disco (SMART, letto con `smartctl` dall'helper).
//! Se il disco sta morendo, una scansione lunga può finirlo: lo diciamo subito.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Nessun segno di guasto.
    Good,
    /// Settori rovinati o in attesa: il disco comincia a cedere.
    Warning,
    /// Il disco stesso dice che sta per guastarsi.
    Failing,
    /// Il disco non dà informazioni (chiavette, molte schede SD, immagini).
    Unknown,
}

/// Argomenti di `smartctl`: salute e attributi, in JSON.
pub fn smartctl_args(dev: &str) -> Vec<String> {
    vec!["-j".into(), "-H".into(), "-A".into(), dev.into()]
}

/// Legge la risposta JSON di `smartctl -j -H -A`.
pub fn parse_smart(json: &str) -> Health {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return Health::Unknown;
    };
    let passed = v.pointer("/smart_status/passed").and_then(Value::as_bool);
    if passed == Some(false) {
        return Health::Failing;
    }
    // Dischi SATA: settori riassegnati, in attesa, illeggibili.
    let mut bad = 0u64;
    if let Some(t) = v
        .pointer("/ata_smart_attributes/table")
        .and_then(Value::as_array)
    {
        for a in t {
            let id = a.get("id").and_then(Value::as_u64).unwrap_or(0);
            if matches!(id, 5 | 197 | 198) {
                bad += a.pointer("/raw/value").and_then(Value::as_u64).unwrap_or(0);
            }
        }
    }
    // Dischi NVMe: avvisi critici ed errori sui dati.
    if let Some(n) = v.get("nvme_smart_health_information_log") {
        if n.get("critical_warning")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            != 0
        {
            return Health::Failing;
        }
        bad += n.get("media_errors").and_then(Value::as_u64).unwrap_or(0);
    }
    if bad > 0 {
        return Health::Warning;
    }
    if passed == Some(true) {
        Health::Good
    } else {
        Health::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn smart() {
        assert_eq!(parse_smart("non json"), Health::Unknown);
        assert_eq!(
            parse_smart(r#"{"smart_status":{"passed":true}}"#),
            Health::Good
        );
        assert_eq!(
            parse_smart(r#"{"smart_status":{"passed":false}}"#),
            Health::Failing
        );
        let sata = r#"{"smart_status":{"passed":true},"ata_smart_attributes":{"table":[
            {"id":5,"raw":{"value":0}},{"id":197,"raw":{"value":8}}]}}"#;
        assert_eq!(parse_smart(sata), Health::Warning);
        let nvme = r#"{"smart_status":{"passed":true},"nvme_smart_health_information_log":{"critical_warning":1}}"#;
        assert_eq!(parse_smart(nvme), Health::Failing);
        // Chiavetta USB: smartctl non sa niente.
        assert_eq!(
            parse_smart(r#"{"smartctl":{"exit_status":2}}"#),
            Health::Unknown
        );
    }
}

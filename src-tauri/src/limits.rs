//! Per-device speed limits (MAC -> down/up Mbit/s) enforced on the router.
//!
//! Implemented as nftables rate policers in a dedicated forward chain. The
//! rules live in `/etc/nftables.d/oc-limits.nft`, which fw4 includes on its
//! own, so they survive firewall reloads and router reboots.
//!
//! Matches (verified live on the target router): in the inet forward chain
//! the ethernet header is visible on the ingress side only, so
//! - upload (client -> router): `ether saddr` — matches by MAC, covers IPv4+IPv6;
//! - download (router -> client): `ip daddr` — the client's IPv4 from the
//!   latest snapshot. Without a known IPv4 no download rule is written (a
//!   MAC match was measured to never hit for routed download traffic); the
//!   monitor re-applies once the device shows up with an IP.
//!
//! (tc/HTB shaping was the first choice, but common OpenWrt builds ship no
//! `cls_flower`, so MAC matching there is not available; nft is always there.)

use crate::settings::SpeedLimit;
use crate::snapshot::AppState;
use std::collections::HashMap;
use std::time::Duration;

const NFT_FILE: &str = "/etc/nftables.d/oc-limits.nft";
const CHAIN: &str = "oc_limits";
const MAX_MBIT: u32 = 10_000;

/// "AA:BB:CC:DD:EE:FF" (exactly this form; nothing else may reach the shell).
fn is_mac(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 17
        && b.iter().enumerate().all(|(i, c)| {
            if i % 3 == 2 {
                *c == b':'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// dotted-quad IPv4, no shell-relevant characters possible
fn is_ip(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit()) && p.parse::<u16>().map(|v| v <= 255).unwrap_or(false)
        })
}

/// Render the chain body (without the header/braces). Sorted, so the same
/// limits always give the same text and re-applying is a no-op.
/// `ips` — MAC -> client IPv4 from the latest snapshot (for ip daddr).
fn render_chain(limits: &HashMap<String, SpeedLimit>, ips: &HashMap<String, String>) -> String {
    let mut macs: Vec<&String> = limits.keys().filter(|m| is_mac(m)).collect();
    macs.sort();
    let mut out = String::new();
    for mac in macs {
        let l = &limits[mac];
        let m = mac.to_lowercase();
        let rate_rule = |mbit: u32, match_expr: String, dir: &str| -> String {
            let mbit = mbit.min(MAX_MBIT);
            if mbit == 0 {
                return String::new();
            }
            let rate = mbit * 125;
            let burst = (rate / 10).max(16);
            format!(
                "\t{match_expr} limit rate over {rate} kbytes/second burst {burst} kbytes counter drop comment \"oc-limit-{dir}\"\n"
            )
        };
        // download: by client IPv4 only; no IP known -> no rule (see module doc)
        if let Some(ip) = ips.get(mac).filter(|ip| is_ip(ip)) {
            out.push_str(&rate_rule(l.down_mbit, format!("ip daddr {ip}"), "daddr"));
        }
        // upload: MAC match (verified to work in inet forward, covers IPv6 too)
        out.push_str(&rate_rule(l.up_mbit, format!("ether saddr {m}"), "saddr"));
    }
    out
}

/// Idempotent apply script: does nothing when the file already matches.
fn build_script(limits: &HashMap<String, SpeedLimit>, ips: &HashMap<String, String>) -> String {
    let rules = render_chain(limits, ips);
    let want = if rules.is_empty() {
        String::new()
    } else {
        // ровно одна закрывающая скобка цепочки (без таблицы — её добавляет fw4)
        format!("chain {CHAIN} {{\n\ttype filter hook forward priority filter; policy accept;\n{rules}{}\n", "}")
    };
    let mut s = String::from("exec 2>&1\n");
    s.push_str(&format!("F={NFT_FILE}\n"));
    s.push_str("WANT=$(cat <<'OCEOF'\n");
    s.push_str(&want);
    s.push_str("OCEOF\n)\n");
    s.push_str("CUR=$(cat \"$F\" 2>/dev/null)\n");
    s.push_str("if [ \"$CUR\" = \"$WANT\" ]; then echo OCDATA:same; exit 0; fi\n");
    s.push_str("if [ -n \"$WANT\" ]; then\n");
    // validate in a throw-away table first: a broken include must never
    // reach fw4, a failed firewall reload would leave the router exposed
    s.push_str(&format!(
        // NB: $() strips the trailing newline, so %s needs an explicit \n —
        // otherwise the chain brace and table brace merge into `}}`
        "\tprintf 'table inet oc_chk {{\\n%s\\n}}\\n' \"$WANT\" | nft -c -f - || {{ echo OCERR:syntax; exit 0; }}\n"
    ));
    s.push_str("\tmkdir -p /etc/nftables.d\n");
    s.push_str("\tprintf '%s\\n' \"$WANT\" > \"$F.tmp\" && mv \"$F.tmp\" \"$F\" || { echo OCERR:write; exit 0; }\n");
    s.push_str("else\n");
    s.push_str(&format!(
        "\t[ -f \"$F\" ] || {{ echo OCDATA:same; exit 0; }}\n\trm -f \"$F\"\n\tnft delete chain inet fw4 {CHAIN} 2>/dev/null\n"
    ));
    s.push_str("fi\n");
    s.push_str("/etc/init.d/firewall reload\n");
    s.push_str(&format!(
        "HAVE=$(nft list chain inet fw4 {CHAIN} 2>/dev/null | grep -c 'oc-limit-')\n"
    ));
    s.push_str(&format!(
        "NEED=$(printf '%s\\n' \"$WANT\" | grep -c 'oc-limit-')\n"
    ));
    s.push_str("if [ \"$HAVE\" = \"$NEED\" ]; then echo OCDATA:applied:$NEED; else echo OCERR:applied; fi\n");
    s
}

fn explain(err: &str) -> String {
    match err {
        "syntax" => "роутер не принял правила nftables".into(),
        "write" => "не удалось записать файл правил на роутер".into(),
        // the chain is not in the running ruleset after the reload
        "applied" => "firewall не применил правила лимита (проверьте, что используется fw4)".into(),
        other => other.to_string(),
    }
}

fn parse_output(out: &str) -> Result<(), String> {
    for line in out.lines() {
        if let Some(err) = line.trim().strip_prefix("OCERR:") {
            return Err(explain(err.trim()));
        }
    }
    if out.lines().any(|l| l.trim().starts_with("OCDATA:")) {
        Ok(())
    } else {
        Err(format!(
            "неожиданный ответ роутера: {}",
            out.trim().chars().take(200).collect::<String>()
        ))
    }
}

/// Apply the saved limits over the pooled SSH session. `ips` — MAC -> client
/// IPv4 from the latest snapshot (used for the ip daddr download rules).
pub async fn apply(state: &AppState, ips: &HashMap<String, String>) -> Result<(), String> {
    let (host, user, pass, limits) = {
        let s = state.settings.inner.read();
        (s.host.clone(), s.username.clone(), s.password(), s.limits.clone())
    };
    let script = build_script(&limits, ips);
    let out = tokio::time::timeout(Duration::from_secs(40), state.ssh.run(&host, &user, &pass, &script))
        .await
        .map_err(|_| "SSH таймаут".to_string())?
        .map_err(|e| format!("SSH: {e}"))?;
    parse_output(&String::from_utf8_lossy(&out))
}

/// Device MACs with a download limit that is NOT enforced right now: the
/// client has no known IPv4 (offline, or IPv6-only). The caller tells the user.
pub fn unenforced_downloads(limits: &HashMap<String, SpeedLimit>, ips: &HashMap<String, String>) -> Vec<String> {
    let mut v: Vec<String> = limits
        .iter()
        .filter(|(mac, l)| l.down_mbit > 0 && is_mac(mac) && !ips.get(*mac).is_some_and(|ip| is_ip(ip)))
        .map(|(mac, _)| mac.clone())
        .collect();
    v.sort();
    v
}

/// MAC -> IPv4 for the devices seen in a snapshot (download rules match on
/// the client's IP, since the ethernet header is not visible for them).
pub fn ips_from_devices(devs: &[crate::snapshot::Device]) -> HashMap<String, String> {
    devs.iter()
        .filter(|d| is_ip(&d.ip))
        .map(|d| (d.mac.to_uppercase(), d.ip.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_is_stable_and_safe() {
        let mut m = HashMap::new();
        m.insert("3C:13:5A:C1:40:04".to_string(), SpeedLimit { down_mbit: 10, up_mbit: 2 });
        let mut ipm = HashMap::new();
        ipm.insert("3C:13:5A:C1:40:04".to_string(), "192.168.1.33".to_string());
        let a = build_script(&m, &ipm);
        let b = build_script(&m, &ipm);
        assert_eq!(a, b);
        // download matches by client IPv4 (eth header is not visible for
        // routed download traffic in the inet forward chain)
        assert!(a.contains("ip daddr 192.168.1.33 limit rate over 1250 kbytes/second burst 125 kbytes"));
        assert!(a.contains("ether saddr 3c:13:5a:c1:40:04 limit rate over 250 kbytes/second burst 25 kbytes"));
        // no IP known -> no download rule at all, upload rule stays
        let noip = build_script(&m, &HashMap::new());
        assert!(!noip.contains("ip daddr") && noip.contains("ether saddr"));
        assert_eq!(unenforced_downloads(&m, &HashMap::new()).len(), 1);
        assert!(unenforced_downloads(&m, &ipm).is_empty());
        // a tampered MAC never reaches the router
        m.insert("aa; rm -rf /".to_string(), SpeedLimit { down_mbit: 1, up_mbit: 1 });
        ipm.insert("aa; rm -rf /".to_string(), "1.2.3.4; rm".to_string());
        assert!(!build_script(&m, &ipm).contains("rm -rf"));
        // a valid MAC with a tampered IP (not dotted quad) -> no download rule
        ipm.insert("3C:13:5A:C1:40:04".to_string(), "1.2.3.4; rm".to_string());
        assert!(!build_script(&m, &ipm).contains("1.2.3.4; rm"));
        assert!(!build_script(&m, &ipm).contains("ip daddr"));
        // validation wraps the chain in a table: one opening, one closing brace
        assert!(a.contains("printf 'table inet oc_chk {\\n%s\\n}\\n' \"$WANT\" | nft -c -f -"));
        assert_eq!(a.matches("chain oc_limits {").count(), 1);
        // exactly one closing brace inside WANT (double `}` is a syntax error)
        assert_eq!(a.matches("\n}}\n").count(), 0);
        assert!(is_ip("192.168.1.1") && !is_ip("999.1.1.1") && !is_ip("1.2.3"));
        assert!(is_mac("AA:BB:CC:DD:EE:FF") && !is_mac("AA:BB:CC:DD:EE"));
    }

    #[test]
    fn output_parsing() {
        assert!(parse_output("foo\nOCDATA:same\n").is_ok());
        assert!(parse_output("OCDATA:applied:2").is_ok());
        assert!(parse_output("OCDATA:applied:0\nOCERR:applied").is_err());
        assert!(parse_output("").is_err());
    }
}

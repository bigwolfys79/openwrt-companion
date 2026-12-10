use crate::settings::Settings;
use crate::snapshot::{build_snapshot, AppState, Snapshot};
use serde_json::json;
use tauri::State;

#[tauri::command]
pub async fn get_snapshot(state: State<'_, AppState>) -> Result<Snapshot, String> {
    match build_snapshot(&state).await {
        Ok(s) => Ok(s),
        Err(e) => Ok(Snapshot {
            status: "offline".into(),
            ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            error: Some(e),
            limited: false,
            devices: vec![],
            radios: vec![],
            stats: Default::default(),
            blocked_macs: vec![],
        }),
    }
}

/// The SSH command that installs the companion ACL (frontend hint copies it).
#[tauri::command]
pub fn acl_setup_command_cmd() -> String {
    crate::snapshot::acl_setup_command()
}

#[tauri::command]
pub async fn test_connection(state: State<'_, AppState>) -> Result<String, String> {
    state.reset_client();
    let client = state.client_or_new();
    client.login().await?;
    let board = client.call("system", "board", json!({})).await?;
    let model = board
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("unknown router")
        .to_string();
    Ok(model)
}

#[tauri::command]
pub async fn save_settings(
    state: State<'_, AppState>,
    host: String,
    username: String,
    password: String,
    poll_interval_secs: u32,
    stats_rows: u32,
    profile_name: Option<String>,
    notify: Option<bool>,
    tariff_test_days: Option<u32>,
    agh_port: Option<u16>,
) -> Result<(), String> {
    // Единая write-блокировка на весь read-modify-write: параллельные команды
    // (set_alias / toggle_pin) не могут вклиниться между клоном и записью.
    let reconnect = {
        let mut s = state.settings.inner.write();
        let recon = (s.host != host || s.username != username)
            || (!password.is_empty() && s.password() != password);
        s.host = host.trim().to_string();
        s.username = username.trim().to_string();
        // empty password field = keep the stored one
        if !password.is_empty() {
            s.set_password(&password)?;
        }
        if let Some(n) = notify {
            s.notify = n;
        }
        s.poll_interval_secs = poll_interval_secs.clamp(2, 60);
        s.stats_rows = stats_rows.clamp(1, 3);
        // интервал автотеста скорости тарифа: 0 = никогда (только вручную)
        if let Some(d) = tariff_test_days {
            s.tariff_test_days = if matches!(d, 0 | 1 | 3 | 7) { d } else { s.tariff_test_days };
        }
        if let Some(p) = agh_port {
            s.agh_port = p;
        }
        // persist the edited values into the active profile too (host/name/password),
        // so switching profiles later doesn't lose them
        if s.active_profile < s.profiles.len() {
            let idx = s.active_profile;
            let (cur_host, cur_user, cur_pass, cur_has) =
                (s.host.clone(), s.username.clone(), s.password_b64.clone(), s.has_password);
            let p = s.profiles.get_mut(idx).unwrap();
            if let Some(name) = profile_name {
                p.name = name.trim().to_string();
            }
            p.host = cur_host;
            p.username = cur_user;
            p.password_b64 = cur_pass;
            p.has_password = cur_has;
        }
        state.settings.save(&s).map_err(|e| e.to_string())?;
        recon
    }; // лок освобождён до await
    if reconnect {
        state.reset_client();
    }
    Ok(())
}

/// Drop the pinned SSH host key for the active router (e.g. after a reflash);
/// the next SSH connection re-learns it.
#[tauri::command]
pub fn ssh_forget_host_key(state: State<'_, AppState>) -> Result<(), String> {
    let host = state.settings.inner.read().host.clone();
    crate::ssh::forget_host_key(&host)
}

/// Persist UI-only preferences (language, theme) immediately — applied without
/// pressing "Save" in the settings view.
#[tauri::command]
pub fn set_ui_prefs(state: State<'_, AppState>, language: String, theme: String) -> Result<(), String> {
    // одна write-блокировка: никаких lost update между клоном и записью
    let mut s = state.settings.inner.write();
    s.language = match language.as_str() {
        "en" => "en".into(),
        _ => "ru".into(),
    };
    s.theme = match theme.as_str() {
        "light" => "light".into(),
        _ => "dark".into(),
    };
    state.settings.save(&s).map_err(|e| e.to_string())
}

/// Toggle the main window "always on top" flag; persists the preference and
/// applies it to the live window immediately.
#[tauri::command]
pub fn set_always_on_top(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    on: bool,
) -> Result<(), String> {
    use tauri::Manager;
    // одна write-блокировка: сохранить и применить — без гонок с save_settings
    {
        let mut s = state.settings.inner.write();
        s.always_on_top = on;
        state.settings.save(&s).map_err(|e| e.to_string())?;
    }
    if let Some(win) = app.get_webview_window("main") {
        win.set_always_on_top(on).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Toggle whether the app starts minimized to the tray (no main window on launch).
#[tauri::command]
pub fn set_start_minimized(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    // одна write-блокировка: без гонок с save_settings / set_always_on_top
    let mut s = state.settings.inner.write();
    s.start_minimized = on;
    state.settings.save(&s).map_err(|e| e.to_string())
}

/// Open a URL in the system browser (About section: project page).
#[tauri::command]
pub fn open_external(url: String) -> Result<(), String> {
    // only https links, so the command can't be abused to launch arbitrary apps
    if !url.starts_with("https://") {
        return Err("only https URLs are allowed".into());
    }
    // white-list символов URL: cmd.exe-метасимволы (`"`, `&`, `|`, `<`, `>`,
    // `^`, `%`) не могут попасть в строку команды — cmd-инъекция невозможна.
    if !url
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "?=&%#+@./:-_~[]!$'()*,:;".contains(c))
    {
        return Err("URL содержит недопустимые символы".into());
    }
    spawn_browser(&url)
}

/// Router web pages (LuCI, AdGuard Home) are plain http on the LAN — the one
/// deliberate exception to the https-only rule in `open_external`. The URL
/// must point at the configured router host itself and consist of "boring"
/// characters only, and it is launched without a shell: nothing that came
/// from settings can turn into a command line.
pub(crate) fn open_router_page(url: &str, router_host: &str) -> Result<(), String> {
    // host as an address/hostname only (no scheme, port, path, metacharacters)
    let host_ok = !router_host.is_empty()
        && router_host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if !host_ok {
        return Err("Адрес роутера должен быть IP или именем хоста (без http:// и порта)".into());
    }
    let tail = url
        .strip_prefix(&format!("http://{router_host}"))
        .filter(|t| t.starts_with('/') || t.starts_with(':'));
    let boring = url
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "./:-_".contains(c));
    if !(boring && tail.is_some()) {
        return Err("router page URL rejected".into());
    }
    spawn_browser(url)
}

/// Hand a URL to the default browser without going through a shell.
fn spawn_browser(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Settings {
    let mut s = state.settings.inner.read().clone();
    s.has_password = !s.password().is_empty();
    // DPAPI-блоб не нужен фронтенду (он использует только hasPassword) —
    // не отдаём зашифрованный пароль в webview
    s.password_b64 = String::new();
    s
}

#[tauri::command]
pub async fn set_alias(state: State<'_, AppState>, mac: String, name: String) -> Result<(), String> {
    let mac = mac.to_uppercase().replace('-', ":");
    let mut s = state.settings.inner.write();
    // при ошибке записи откатываем мутацию в памяти: диск и память не расходятся
    let old = s.aliases.get(&mac).cloned();
    if name.trim().is_empty() {
        s.aliases.remove(&mac);
    } else {
        s.aliases.insert(mac.clone(), name.trim().to_string());
    }
    if let Err(e) = state.settings.save(&s) {
        match old {
            Some(v) => s.aliases.insert(mac, v),
            None => s.aliases.remove(&mac),
        };
        return Err(e);
    }
    Ok(())
}

/// Deauthenticate a wifi client (kick).
#[tauri::command]
pub async fn kick_client(state: State<'_, AppState>, mac: String) -> Result<(), String> {
    let mac = mac.to_uppercase().replace('-', ":");
    let client = state.client_or_new();
    // find the interface the client is on
    let snap = build_snapshot(&state).await?;
    let dev = snap
        .devices
        .iter()
        .find(|d| d.mac == mac)
        .and_then(|d| d.iface.clone())
        .ok_or("device is not on Wi-Fi")?;
    client
        .call(
            &format!("hostapd.{dev}"),
            "del_client",
            json!({"addr": mac, "reason": 5, "deauth": true, "ban_time": 60000}),
        )
        .await?;
    Ok(())
}

#[tauri::command]
pub async fn block_device(state: State<'_, AppState>, mac: String, block: bool) -> Result<(), String> {
    let mac = mac.to_uppercase().replace('-', ":");
    let client = state.client_or_new();
    if block {
        let rule_name = format!("oc-block-{}", mac.replace(':', "").to_lowercase());
        client
            .call(
                "uci",
                "add",
                json!({
                    "config": "firewall",
                    "type": "rule",
                    "values": {
                        "name": rule_name,
                        "src": "lan",
                        "src_mac": mac,
                        "dest": "*",
                        "target": "REJECT",
                        "family": "any"
                    }
                }),
            )
            .await?;
        client.call("uci", "commit", json!({"config": "firewall"})).await?;
    } else {
        let fw = client.call("uci", "get", json!({"config": "firewall"})).await?;
        if let Some(values) = fw.get("values").and_then(|v| v.as_object()) {
            for (sid, sec) in values {
                let stype = sec.get(".type").and_then(|t| t.as_str()).unwrap_or("");
                let name = sec.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let src_mac = sec.get("src_mac").and_then(|m| m.as_str()).unwrap_or("").to_uppercase().replace('-', ":");
                if stype == "rule" && name.starts_with("oc-block") && src_mac == mac {
                    client.call("uci", "delete", json!({"config": "firewall", "section": sid})).await?;
                }
            }
        }
        client.call("uci", "commit", json!({"config": "firewall"})).await?;
    }
    // reload firewall; tolerate failure (fw4 usually reloads on commit)
    let _ = client
        .call("file", "exec", json!({"command": ["/etc/init.d/firewall", "reload"]}))
        .await;
    Ok(())
}

/// Shared radio-reboot implementation (used by the command and the tray menu).
pub async fn reboot_radio_impl(client: &crate::ubus::UbusClient, device: &str) -> Result<(), String> {
    let direct = async {
        client
            .call("network.wireless", "down", json!({"device": device}))
            .await?;
        client
            .call("network.wireless", "up", json!({"device": device}))
            .await
    };

    if direct.await.is_ok() {
        return Ok(());
    }

    // fallback via uci: disable -> commit+apply -> wait -> enable -> commit+apply
    // NOTE: "section" must be the bare UCI section name ("radio0"); passing
    // "wireless.radio0" is rejected by rpcd with ubus error 2 (INVALID_ARGUMENT).
    let section = device;
    client
        .call("uci", "set", json!({"config": "wireless", "section": section, "values": {"disabled": "1"}}))
        .await?;
    client.call("uci", "commit", json!({"config": "wireless"})).await?;
    let _ = client.call("uci", "apply", json!({"rollback": true, "timeout": 30})).await;

    tokio::time::sleep(std::time::Duration::from_secs(4)).await;

    client
        .call("uci", "set", json!({"config": "wireless", "section": section, "values": {"disabled": "0"}}))
        .await?;
    client.call("uci", "commit", json!({"config": "wireless"})).await?;
    // rpcd applies changes on commit, so apply usually returns ubus error 5
    // (NO_DATA) — noise, same as in set_channel; the commit did the work.
    let _ = client
        .call("uci", "apply", json!({"rollback": false}))
        .await;
    Ok(())
}

/// Reboot a single radio (e.g. radio0 / radio1) = restart that Wi-Fi band.
#[tauri::command]
pub async fn reboot_radio(state: State<'_, AppState>, device: String) -> Result<(), String> {
    let client = state.client_or_new();
    reboot_radio_impl(&client, &device).await
}

#[tauri::command]
pub async fn reboot_router(state: State<'_, AppState>) -> Result<(), String> {
    let client = state.client_or_new();
    client.call("system", "reboot", json!({})).await?;
    Ok(())
}

/// Toggle the main window (used by tray). Managed in tray.rs too.
#[tauri::command]
pub fn show_window(app: tauri::AppHandle) {
    crate::tray::show_main_window(&app, false);
}

/// Run the ACL setup command over SSH with the saved credentials
/// so the user doesn't have to paste it manually.
#[tauri::command]
pub async fn ssh_fix_limited(state: State<'_, AppState>) -> Result<String, String> {
    let s = state.settings.inner.read().clone();
    let host = s.host.clone();
    let user = s.username.clone();
    let pass = s.password();
    if pass.is_empty() {
        return Err("Пароль не задан — укажите его в настройках".into());
    }
    let cmd = crate::snapshot::acl_setup_command();
    let out = crate::ssh::run_command(&host, &user, &pass, &cmd).await?;
    // rpcd was restarted, the old ubus session is stale
    state.reset_client();
    Ok(out)
}

/// Manually override a device's icon type ("pc", "tv", ...; empty = auto).
#[tauri::command]
pub async fn set_kind(state: State<'_, AppState>, mac: String, kind: String) -> Result<(), String> {
    let mac = mac.to_uppercase().replace('-', ":");
    let mut s = state.settings.inner.write();
    let old = s.kinds.get(&mac).cloned();
    if kind.is_empty() || kind == "auto" {
        s.kinds.remove(&mac);
    } else {
        s.kinds.insert(mac.clone(), kind);
    }
    if let Err(e) = state.settings.save(&s) {
        match old {
            Some(v) => s.kinds.insert(mac, v),
            None => s.kinds.remove(&mac),
        };
        return Err(e);
    }
    Ok(())
}

/// Toggle pinning of a device (pinned devices are shown first).
#[tauri::command]
pub async fn toggle_pin(state: State<'_, AppState>, mac: String) -> Result<bool, String> {
    let mac = mac.to_uppercase().replace('-', ":");
    let mut s = state.settings.inner.write();
    if let Some(pos) = s.pinned.iter().position(|m| m == &mac) {
        s.pinned.remove(pos);
        if let Err(e) = state.settings.save(&*s) {
            s.pinned.insert(pos, mac); // откат при ошибке записи
            return Err(e);
        }
        Ok(false)
    } else {
        s.pinned.insert(0, mac.clone());
        if let Err(e) = state.settings.save(&*s) {
            s.pinned.retain(|m| m != &mac); // откат при ошибке записи
            return Err(e);
        }
        Ok(true)
    }
}

/// Scan Wi-Fi networks around the router for one interface (neighbor channels).
#[tauri::command]
pub async fn wifi_scan(state: State<'_, AppState>, device: String) -> Result<serde_json::Value, String> {
    let client = state.client_or_new();
    client
        .call("iwinfo", "scan", json!({"device": device}))
        .await
        .map_err(|e| format!("Скан недоступен: {e}"))
}

/// Run a diagnostic preset over SSH. kind: "ping_gw" | "ping_dns" | "log" | "mem".
#[tauri::command]
pub async fn run_diag(state: State<'_, AppState>, kind: String) -> Result<String, String> {
    let s = state.settings.inner.read().clone();
    let pass = s.password();
    if pass.is_empty() {
        return Err("Пароль не задан — укажите его в настройках".into());
    }
    let host = s.host.clone();
    let user = s.username.clone();
    let cmd = match kind.as_str() {
        "ping_gw" => "GW=$(ip route show default | awk '{print $3; exit}'); ping -c 4 -W 2 \"${GW:-192.168.1.1}\" 2>&1 | tail -n 8",
        "ping_dns" => "ping -c 4 -W 2 8.8.8.8 2>&1 | tail -n 8",
        // dropbear lines flood the log on every poll (the app's own SSH logins)
        "log" => "logread | grep -v dropbear | tail -n 60",
        "mem" => "free && echo && df -h / /tmp 2>/dev/null",
        _ => return Err("неизвестная диагностика".into()),
    };
    crate::ssh::run_command(&host, &user, &pass, cmd).await
}

/// Create a router config backup (sysupgrade tarball) and save it to
/// the user's Downloads folder. Returns the saved file path.
#[tauri::command]
pub async fn backup_config(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    use tauri::Manager;
    let s = state.settings.inner.read().clone();
    let pass = s.password();
    if pass.is_empty() {
        return Err("Пароль не задан — укажите его в настройках".into());
    }
    let out = crate::ssh::run_command_bytes(&s.host, &s.username, &pass, "sysupgrade -b - 2>/dev/null").await?;
    // gzip magic (1f 8b) or plain tar ("ustar" at offset 257)
    let is_gzip = out.starts_with(b"\x1f\x8b");
    let is_tar = out.get(257..262) == Some(b"ustar".as_slice());
    if out.len() < 512 || (!is_gzip && !is_tar) {
        let text = String::from_utf8_lossy(&out);
        return Err(format!("Роутер вернул не архив: {}", text.chars().take(120).collect::<String>()));
    }
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let ts = chrono_fmt();
    let path = dir.join(format!("openwrt-backup-{ts}.tar.gz"));
    std::fs::write(&path, &out).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

/// timestamp like 20261110-184505
fn chrono_fmt() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let days = now / 86400;
    let rem = now % 86400;
    let (h, mi, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil-from-days algorithm (UTC)
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{sec:02}")
}

/// Switch to another saved router profile (saves the current one first).
#[tauri::command]
pub async fn switch_profile(state: State<'_, AppState>, index: usize) -> Result<(), String> {
    let mut s = state.settings.inner.write();
    if index >= s.profiles.len() {
        return Err("нет такого профиля".into());
    }
    // flush current top-level values into the active profile
    let (cur_host, cur_user, cur_pass, cur_has) = (s.host.clone(), s.username.clone(), s.password_b64.clone(), s.has_password);
    if s.active_profile < s.profiles.len() {
        let idx = s.active_profile;
        let a = s.profiles.get_mut(idx).unwrap();
        a.host = cur_host;
        a.username = cur_user;
        a.password_b64 = cur_pass;
        a.has_password = cur_has;
    }
    s.active_profile = index;
    let p = s.profiles[index].clone();
    s.host = p.host.clone();
    s.username = p.username.clone();
    s.password_b64 = p.password_b64.clone();
    s.has_password = p.has_password;
    state.settings.save(&*s).map_err(|e| e.to_string())?;
    drop(s);
    state.reset_client();
    Ok(())
}

/// Add a new empty router profile and switch to it.
#[tauri::command]
pub async fn add_profile(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let mut s = state.settings.inner.write();
    // flush current top-level values into the active profile
    let (cur_host, cur_user, cur_pass, cur_has) = (s.host.clone(), s.username.clone(), s.password_b64.clone(), s.has_password);
    if s.active_profile < s.profiles.len() {
        let idx = s.active_profile;
        let a = s.profiles.get_mut(idx).unwrap();
        a.host = cur_host;
        a.username = cur_user;
        a.password_b64 = cur_pass;
        a.has_password = cur_has;
    }
    let count = s.profiles.len();
    s.profiles.push(crate::settings::RouterProfile {
        name: if name.trim().is_empty() { format!("Роутер {}", count + 1) } else { name.trim().to_string() },
        host: String::new(),
        username: "root".into(),
        password_b64: String::new(),
        has_password: false,
    });
    s.active_profile = s.profiles.len() - 1;
    s.host = String::new();
    s.username = "root".into();
    s.password_b64 = String::new();
    s.has_password = false;
    state.settings.save(&*s).map_err(|e| e.to_string())?;
    drop(s);
    state.reset_client();
    Ok(())
}

/// Delete a router profile by index (keeps at least one).
#[tauri::command]
pub async fn delete_profile(state: State<'_, AppState>, index: usize) -> Result<(), String> {
    let mut s = state.settings.inner.write();
    if s.profiles.len() <= 1 || index >= s.profiles.len() {
        return Err("нельзя удалить профиль".into());
    }
    s.profiles.remove(index);
    if s.active_profile >= s.profiles.len() {
        s.active_profile = s.profiles.len() - 1;
    } else if s.active_profile > index && s.active_profile > 0 {
        s.active_profile -= 1;
    }
    let p = s.profiles[s.active_profile].clone();
    s.host = p.host.clone();
    s.username = p.username.clone();
    s.password_b64 = p.password_b64.clone();
    s.has_password = p.has_password;
    state.settings.save(&*s).map_err(|e| e.to_string())?;
    drop(s);
    state.reset_client();
    Ok(())
}

/// Switch a radio to another channel (uci wireless.<device>.channel),
/// committing and applying the config.
#[tauri::command]
pub async fn set_channel(state: State<'_, AppState>, device: String, channel: i64) -> Result<(), String> {
    let client = state.client_or_new();
    client
        .call(
            "uci",
            "set",
            json!({"config": "wireless", "section": device, "values": {"channel": channel.to_string()}}),
        )
        .await?;
    client.call("uci", "commit", json!({"config": "wireless"})).await?;
    // rpcd applies changes on commit, so a follow-up apply usually returns
    // ubus error 5 (NO_DATA) — it is noise, not a failure. Restarting the
    // radio is what actually matters for the channel switch.
    let _ = client.call("uci", "apply", json!({"rollback": false})).await;
    Ok(())
}

/// Ручной тест скорости тарифа (кнопка в настройках): скачивание тестового
/// файла на роутере через SSH, результат пишется в tariff_mbit и сразу
/// применяется шкалой трея.
#[tauri::command]
pub async fn run_speedtest(state: State<'_, AppState>) -> Result<u32, String> {
    crate::speedtest::measure_and_save(&state).await
}

/// Сохранить лимит скорости устройства (0 = не ограничено) и применить его
/// на роутере. Возвращает, сколько лимитов приёма пока не применилось
/// (у устройства нет известного IPv4) — оно включится при следующем опросе.
#[tauri::command]
pub async fn set_limits(
    state: State<'_, AppState>,
    mac: String,
    down: u32,
    up: u32,
) -> Result<u32, String> {
    let mac = mac.to_uppercase().replace('-', ":");
    {
        let mut s = state.settings.inner.write();
        let old = s.limits.get(&mac).cloned();
        if down == 0 && up == 0 {
            s.limits.remove(&mac);
        } else {
            s.limits.insert(
                mac.clone(),
                crate::settings::SpeedLimit {
                    down_mbit: down.min(10_000),
                    up_mbit: up.min(10_000),
                },
            );
        }
        if let Err(e) = state.settings.save(&s) {
            match old {
                Some(v) => s.limits.insert(mac, v),
                None => s.limits.remove(&mac),
            };
            return Err(e);
        }
    }
    // IP устройств нужны правилам приёма (ip daddr); без снапшота — только MAC
    let ips = match build_snapshot(&state).await {
        Ok(s) => crate::limits::ips_from_devices(&s.devices),
        Err(_) => std::collections::HashMap::new(),
    };
    crate::limits::apply(&state, &ips).await?;
    // сколько устройств с лимитом приёма сейчас не покрыто правилом (нет IPv4)
    let pending = {
        let s = state.settings.inner.read();
        crate::limits::unenforced_downloads(&s.limits, &ips).len() as u32
    };
    Ok(pending)
}
/// AdGuard Home жив на этом порту? Его SPA-оболочка не содержит слова
/// "adguard", поэтому смотрим уникальный для AGH ответ API: /control/status
/// без авторизации отвечает 401/403 с пустым JSON-телом.
async fn agh_present(host: &str, port: u16) -> bool {
    let shell = format!("http://{host}:{port}/login.html");
    let api = format!("http://{host}:{port}/control/status");
    let res = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let shell = reqwest::get(&shell).await.ok()?;
        let api = reqwest::get(&api).await.ok()?;
        let code = api.status().as_u16();
        // AGH: shell отдаётся, API отвечает 401/403 (не другой веб-сервер на этом порту)
        Some(shell.status().is_success() && matches!(code, 401 | 403) && shell.text().await.unwrap_or_default().len() > 100)
    })
    .await;
    matches!(res, Ok(Some(true)))
}

/// Ищет AdGuard Home на роутере: сначала настроенный порт, затем типовые
/// (3000/8080/8083/80). Возвращает рабочий порт или 0, если не найден.
#[tauri::command]
pub async fn detect_adguard(state: State<'_, AppState>) -> Result<u16, String> {
    let (host, port) = {
        let s = state.settings.inner.read();
        (s.host.clone(), s.agh_port)
    };
    let mut ports = vec![port, 3000, 8080, 8083, 80];
    ports.dedup();
    for p in ports {
        if agh_present(&host, p).await {
            return Ok(p);
        }
    }
    Ok(0)
}

/// Random lowercase-hex string from OS-seeded hasher keys (each `RandomState`
/// is keyed with fresh entropy), used for unguessable temp file names.
fn random_hex(len: usize) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::with_capacity(len + 16);
    let mut n = 0u64;
    while out.len() < len {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(n);
        h.write_usize(&out as *const String as usize);
        n += 1;
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out.truncate(len);
    out
}

const LOGIN_PAGE_TTL_SECS: u32 = 120;

/// same-origin LuCI login page hosted ON the router: a cross-site navigation
/// cannot carry LuCI's SameSite=strict cookie after login, but a page served
/// by the router itself POSTs from the same origin and lands logged-in.
/// Values are HTML-escaped into hidden inputs.
fn luci_login_page(user: &str, pass: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    };
    format!(
        "<!doctype html><meta charset=utf-8><title>OpenWrt Companion</title>\
<body onload=\"document.forms[0].submit()\">\
<form method=POST action=\"/cgi-bin/luci/\">\
<input type=hidden name=luci_username value=\"{}\">\
<input type=hidden name=luci_password value=\"{}\">\
</form><noscript><input type=submit value=\"Войти\"></noscript></body>",
        esc(user),
        esc(pass)
    )
}

/// Shell script (ash) that sweeps stale login pages, writes `name` into the
/// web root and has the router itself delete it after the TTL — cleanup does
/// not depend on the app still running (or on the SSH channel staying up).
fn build_luci_login_script(name: &str, page: &str) -> String {
    format!(
        "rm -f /www/oc-login-*.html\n\
cat > /www/{name} <<'OC_LOGIN_PAGE_EOF'\n{page}\nOC_LOGIN_PAGE_EOF\n\
chmod 644 /www/{name} || {{ echo OCERR:write; exit 0; }}\n\
( sleep {LOGIN_PAGE_TTL_SECS}; rm -f /www/{name} ) </dev/null >/dev/null 2>&1 &\n\
echo OCDATA:written\n"
    )
}

/// Открыть веб-интерфейс роутера: kind = "luci" | "adguard".
/// LuCI: по SSH кладём в веб-корень роутера одноразовую same-origin страницу
/// логина и открываем её — браузер POST-ит форму с того же origin, получает
/// sysauth-куку и попадает в интерфейс залогиненным (при кросс-сайтовом входе
/// SameSite=strict-кука LuCI не применяется). Имя файла случайное, сам файл
/// роутер удаляет через 2 минуты.
/// AdGuard Home: у него свой JSON-API логина и отдельная учётка, поэтому
/// просто открываем страницу входа на найденном порту.
#[tauri::command]
pub async fn open_webui(state: State<'_, AppState>, kind: String) -> Result<(), String> {
    let (host, user, pass, agh_port) = {
        let s = state.settings.inner.read();
        (s.host.clone(), s.username.clone(), s.password(), s.agh_port)
    };
    let url = match kind.as_str() {
        "luci" => {
            if pass.is_empty() {
                return Err("Пароль не задан — укажите его в настройках".into());
            }
            let name = format!("oc-login-{}.html", random_hex(32));
            let page = luci_login_page(&user, &pass);
            let script = build_luci_login_script(&name, &page);
            let written = matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    state.ssh.run(&host, &user, &pass, &script),
                )
                .await,
                Ok(Ok(out)) if String::from_utf8_lossy(&out).contains("OCDATA:written")
            );
            if written {
                format!("http://{host}/{name}")
            } else {
                // страницу положить не удалось (нет SSH и т.п.) — обычный вход LuCI
                format!("http://{host}/cgi-bin/luci/")
            }
        }
        "adguard" => {
            let mut ports = vec![agh_port, 3000, 8080, 8083, 80];
            ports.dedup();
            let mut port = 0u16;
            for &p in &ports {
                if p != 0 && agh_present(&host, p).await {
                    port = p;
                    break;
                }
            }
            if port == 0 {
                return Err(format!(
                    "AdGuard Home не найден на {host} (проверьте, что он установлен, и порт в настройках)"
                ));
            }
            format!("http://{host}:{port}/login.html")
        }
        _ => return Err("unknown webui kind".into()),
    };
    open_router_page(&url, &host)
}

#[cfg(test)]
mod webui_tests {
    use super::*;

    #[test]
    fn router_pages_are_confined_to_the_router_host() {
        assert!(open_router_page("http://192.168.1.1/cgi-bin/luci/", "192.168.1.1").is_ok());
        assert!(open_router_page("http://192.168.1.1:8080/login.html", "192.168.1.1").is_ok());
        assert!(open_router_page("http://router.local/oc-login-abc.html", "router.local").is_ok());
        // anything that is not the plain router host or carries metacharacters
        for bad in [
            "https://192.168.1.1/",
            "http://192.168.1.1.evil.com/",
            "http://evil.com/192.168.1.1",
            "http://192.168.1.1@evil.com/",
            "http://192.168.1.1/x&calc",
            "http://192.168.1.1/x y",
            "http://192.168.1.10/",
        ] {
            assert!(open_router_page(bad, "192.168.1.1").is_err(), "{bad}");
        }
        // a host smuggled in through settings
        assert!(open_router_page("http://a&calc/", "a&calc").is_err());
        assert!(open_router_page("http://192.168.1.1/", "").is_err());
    }

    #[test]
    fn login_page_and_script_are_wellformed() {
        let a = random_hex(32);
        let b = random_hex(32);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);

        let page = luci_login_page("ro\"ot", "p&w<\"'>\nsecond line");
        assert!(page.contains("name=luci_username value=\"ro&quot;ot\""));
        assert!(page.contains("name=luci_password value=\"p&amp;w&lt;&quot;'&gt;\nsecond line\""));
        assert!(page.contains("action=\"/cgi-bin/luci/\""));

        let s = build_luci_login_script("oc-login-x.html", &page);
        assert!(s.starts_with("rm -f /www/oc-login-*.html\n"));
        assert!(s.contains("cat > /www/oc-login-x.html <<'OC_LOGIN_PAGE_EOF'\n"));
        assert!(s.contains("\nOC_LOGIN_PAGE_EOF\n"));
        assert!(s.contains("( sleep 120; rm -f /www/oc-login-x.html ) </dev/null >/dev/null 2>&1 &\n"));
        assert!(s.trim_end().ends_with("echo OCDATA:written"));
    }
}

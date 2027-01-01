use std::ffi::c_void;
use std::path::Path;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};

#[derive(Clone, Debug)]
pub struct DetectedWindow {
    pub game_name: String,
    pub is_self: bool,
    #[allow(dead_code)]
    pub is_shell: bool,
}

/// Detects the current foreground window and resolves a clean, folder-safe game/app name.
pub fn detect_foreground_window() -> Option<DetectedWindow> {
    let hwnd: HWND = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }

    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }

    if pid == std::process::id() {
        return Some(DetectedWindow {
            game_name: "RustClip".to_string(),
            is_self: true,
            is_shell: false,
        });
    }

    let window_title = read_window_title(hwnd);
    let exe_path = read_process_exe_path(pid);
    let exe_stem = exe_path
        .as_deref()
        .and_then(|p| Path::new(p).file_stem())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    let exe_lower = exe_stem.to_ascii_lowercase();
    if is_shell_process(&exe_lower) {
        return Some(DetectedWindow {
            game_name: "Desktop".to_string(),
            is_self: false,
            is_shell: true,
        });
    }

    let product_name = exe_path
        .as_deref()
        .and_then(read_pe_product_name);

    let resolved = resolve_game_name(&exe_stem, &window_title, product_name.as_deref());
    let sanitized = sanitize_folder_name(&resolved);

    Some(DetectedWindow {
        game_name: sanitized,
        is_self: false,
        is_shell: false,
    })
}

fn is_shell_process(exe_lower: &str) -> bool {
    matches!(
        exe_lower,
        "explorer"
            | "searchhost"
            | "startmenuexperiencehost"
            | "shellexperiencehost"
            | "lockapp"
            | "taskmgr"
            | "dwm"
            | "applicationframehost"
    )
}

fn read_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize]).trim().to_string()
}

fn read_process_exe_path(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok.is_ok() && size > 0 {
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    } else {
        None
    }
}

fn read_pe_product_name(exe_path: &str) -> Option<String> {
    let wide_path: Vec<u16> = exe_path
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut dummy = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide_path.as_ptr()), Some(&mut dummy)) };
    if size == 0 {
        return None;
    }

    let mut data = vec![0u8; size as usize];
    if unsafe {
        GetFileVersionInfoW(
            PCWSTR(wide_path.as_ptr()),
            0,
            size,
            data.as_mut_ptr() as *mut c_void,
        )
    }
    .is_err()
    {
        return None;
    }

    // Read translation table first to query the exact language/codepage string table.
    let mut trans_ptr: *mut c_void = std::ptr::null_mut();
    let mut trans_len: u32 = 0;
    let (lang, codepage) = if unsafe {
        VerQueryValueW(
            data.as_ptr() as *const c_void,
            PCWSTR(to_wide("\\VarFileInfo\\Translation").as_ptr()),
            &mut trans_ptr,
            &mut trans_len,
        )
    }
    .as_bool()
        && !trans_ptr.is_null()
        && trans_len >= 4
    {
        let pair = unsafe { std::slice::from_raw_parts(trans_ptr as *const u16, 2) };
        (pair[0], pair[1])
    } else {
        (0x0409, 0x04B0) // US English Unicode fallback
    };

    for field in ["ProductName", "FileDescription"] {
        let query = format!("\\StringFileInfo\\{:04X}{:04X}\\{}", lang, codepage, field);
        let wide_q = to_wide(&query);
        let mut val_ptr: *mut c_void = std::ptr::null_mut();
        let mut val_len: u32 = 0;
        let ok = unsafe {
            VerQueryValueW(
                data.as_ptr() as *const c_void,
                PCWSTR(wide_q.as_ptr()),
                &mut val_ptr,
                &mut val_len,
            )
        };
        if ok.as_bool() && !val_ptr.is_null() && val_len > 0 {
            let slice = unsafe { std::slice::from_raw_parts(val_ptr as *const u16, val_len as usize) };
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let s = String::from_utf16_lossy(&slice[..end]).trim().to_string();
            if !s.is_empty() && !is_generic_product_name(&s) {
                return Some(s);
            }
        }
    }

    None
}

fn is_generic_product_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("unreal engine")
        || lower.contains("bootstrappackagedgame")
        || lower.contains("unity player")
        || lower.contains("microsoft") && lower.contains("windows")
        || lower == "game"
        || lower == "application"
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Resolves a readable game name from the executable stem, window title, and PE metadata.
pub fn resolve_game_name(
    exe_stem: &str,
    window_title: &str,
    product_name: Option<&str>,
) -> String {
    let lower_exe = exe_stem.trim().to_ascii_lowercase();

    // 1. Check built-in alias table for popular games with cryptic executable names.
    if let Some(alias) = lookup_game_alias(&lower_exe) {
        return alias.to_string();
    }

    // 2. Check window title (clean browser suffixes, skip blank/generic titles).
    let cleaned_title = clean_window_title(window_title);
    if !cleaned_title.is_empty() && !is_generic_title(&cleaned_title) {
        return cleaned_title;
    }

    // 3. Check PE ProductName / FileDescription metadata.
    if let Some(prod) = product_name {
        let p = prod.trim();
        if !p.is_empty() && !is_generic_product_name(p) {
            return p.to_string();
        }
    }

    // 4. Clean the executable stem (strip Unreal/engine shipping suffixes).
    let cleaned_exe = clean_exe_stem(exe_stem);
    if !cleaned_exe.is_empty() {
        return cleaned_exe;
    }

    "Desktop".to_string()
}

fn lookup_game_alias(exe_lower: &str) -> Option<&'static str> {
    let alias = match exe_lower {
        "cs2" | "csgo" => "Counter-Strike 2",
        "valorant-win64-shipping" | "valorant" => "VALORANT",
        "fortniteclient-win64-shipping" | "fortniteclient-win64-shipping_eac" | "fortniteclient-win64-shipping_be" => "Fortnite",
        "gta5" | "gta5_enhanced" | "gtav" => "Grand Theft Auto V",
        "r5apex" | "r5apex_dx12" => "Apex Legends",
        "overwatch" => "Overwatch 2",
        "rocketleague" => "Rocket League",
        "eldenring" => "ELDEN RING",
        "javaw" | "minecraft.windows" | "minecraftlauncher" => "Minecraft",
        "robloxplayerbeta" => "Roblox",
        "rainbowsix" | "rainbowsix_vulkan" | "rainbowsix_be" => "Rainbow Six Siege",
        "dota2" => "Dota 2",
        "tslgame" => "PUBG",
        "cyberpunk2077" => "Cyberpunk 2077",
        "rdr2" => "Red Dead Redemption 2",
        "helldivers2" => "Helldivers 2",
        "destiny2" => "Destiny 2",
        "rustclient" => "Rust",
        "genshinimpact" | "yuanshen" => "Genshin Impact",
        "starrail" => "Honkai Star Rail",
        "league of legends" => "League of Legends",
        "cod" | "modernwarfare" | "warzone" => "Call of Duty",
        "deadbydaylight-win64-shipping" => "Dead by Daylight",
        "marvel-win64-shipping" => "Marvel Rivals",
        "thefinals" | "discovery" | "discovery-win64-shipping" => "THE FINALS",
        "left4dead2" => "Left 4 Dead 2",
        "sotgame" => "Sea of Thieves",
        "deadlock" | "project8" => "Deadlock",
        "palworld-win64-shipping" => "Palworld",
        "bg3" | "bg3_dx11" => "Baldur's Gate 3",
        "warframe.x64" => "Warframe",
        "fc24" | "fc25" | "fifa23" => "EA SPORTS FC",
        "escapefromtarkov" => "Escape from Tarkov",
        "terraria" => "Terraria",
        "stardew valley" => "Stardew Valley",
        "hollow_knight" => "Hollow Knight",
        "hades" | "hades2" => "Hades",
        "witcher3" => "The Witcher 3",
        "sekiro" => "Sekiro",
        "darksoulsiii" => "Dark Souls III",
        "armoredcore6" => "ARMORED CORE VI",
        "monsterhunterworld" => "Monster Hunter World",
        "monsterhunterrise" => "Monster Hunter Rise",
        "subnautica" => "Subnautica",
        "phasmophobia" => "Phasmophobia",
        "lethal company" => "Lethal Company",
        "content warning" => "Content Warning",
        "among us" => "Among Us",
        "fallguys_client_game" => "Fall Guys",
        "beamng.drive.x64" => "BeamNG.drive",
        "forzahorizon5" => "Forza Horizon 5",
        "assettocorsa" | "acs" => "Assetto Corsa",
        "eurotrucks2" => "Euro Truck Simulator 2",
        _ => return None,
    };
    Some(alias)
}

fn is_invisible_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

fn clean_window_title(title: &str) -> String {
    let stripped_invisible: String = title
        .chars()
        .filter(|&c| !is_invisible_format_char(c))
        .collect();
    let mut s = stripped_invisible.trim().to_string();
    // Strip common trailing version/browser tags only if a meaningful prefix exists.
    for suffix in [
        " - Google Chrome",
        " — Mozilla Firefox",
        " - Mozilla Firefox",
        " - Microsoft Edge",
        " - Brave",
        " - Opera",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            if !stripped.trim().is_empty() {
                s = stripped.trim().to_string();
            }
        }
    }
    s
}

fn is_generic_title(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "program manager" | "desktop" | "settings" | "windows input experience"
    )
}

fn clean_exe_stem(stem: &str) -> String {
    let mut s = stem.trim().to_string();
    let lower = s.to_ascii_lowercase();
    for suffix in [
        "-win64-shipping",
        "-wingdk-shipping",
        "-win32-shipping",
        "_win64_shipping",
        "_shipping",
        "_dx12",
        "_dx11",
        "_vulkan",
        "_x64",
        "-x64",
        ".x64",
    ] {
        if lower.ends_with(suffix) && s.len() > suffix.len() {
            s.truncate(s.len() - suffix.len());
            break;
        }
    }
    s.replace(['_', '-'], " ").trim().to_string()
}

/// Converts any string into a safe Windows folder name.
pub fn sanitize_folder_name(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut last_was_space = false;

    for ch in raw.chars() {
        if is_invisible_format_char(ch) {
            continue;
        } else if ch.is_control()
            || matches!(
                ch,
                '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        {
            if !last_was_space {
                cleaned.push(' ');
                last_was_space = true;
            }
        } else if ch.is_whitespace() {
            if !last_was_space {
                cleaned.push(' ');
                last_was_space = true;
            }
        } else {
            cleaned.push(ch);
            last_was_space = false;
        }
    }

    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        return "Desktop".to_string();
    }

    // Cap folder name length safely at 64 Unicode chars.
    let mut out: String = trimmed.chars().take(64).collect();
    out = out.trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() {
        return "Desktop".to_string();
    }

    // Avoid Windows reserved device names.
    let upper = out.to_ascii_uppercase();
    let is_reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        out.push_str("_Game");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_resolution_works() {
        assert_eq!(
            resolve_game_name("VALORANT-Win64-Shipping", "VALORANT  ", None),
            "VALORANT"
        );
        assert_eq!(
            resolve_game_name("cs2", "Counter-Strike 2", None),
            "Counter-Strike 2"
        );
        assert_eq!(
            resolve_game_name("GTA5_Enhanced", "Grand Theft Auto V", None),
            "Grand Theft Auto V"
        );
    }

    #[test]
    fn shipping_suffix_cleaned() {
        assert_eq!(
            resolve_game_name("MyCoolGame-Win64-Shipping", "", None),
            "MyCoolGame"
        );
    }

    #[test]
    fn sanitize_illegal_and_reserved() {
        assert_eq!(
            sanitize_folder_name("Star Wars: Jedi / Survivor?"),
            "Star Wars Jedi Survivor"
        );
        assert_eq!(sanitize_folder_name("CON"), "CON_Game");
        assert_eq!(sanitize_folder_name("   ...   "), "Desktop");
        assert_eq!(sanitize_folder_name("Game   Name..."), "Game Name");
        assert_eq!(
            sanitize_folder_name("\u{FEFF}\u{200B}TH\u{200B}E \u{FEFF}FINA\u{200B}LS"),
            "THE FINALS"
        );
    }
}

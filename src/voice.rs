use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui::Context as EguiContext;
use parking_lot::RwLock;
use windows::core::{w, Interface, IUnknown, PCWSTR, PWSTR};
use windows::Win32::Media::Speech::{
    ISpAudio, ISpObjectToken, ISpObjectTokenCategory, ISpRecoContext, ISpRecoGrammar,
    ISpRecoResult, ISpRecognizer, SpInprocRecognizer, SpObjectToken, SpObjectTokenCategory,
    SPCAT_AUDIOIN, SPEI_RECOGNITION, SPEI_RESERVED1, SPEI_RESERVED2, SPET_LPARAM_IS_OBJECT,
    SPET_LPARAM_IS_POINTER, SPET_LPARAM_IS_STRING, SPLO_STATIC, SPRAF_Active, SPRAF_TopLevel,
    SPRST_ACTIVE_ALWAYS, SPRS_ACTIVE, SPSTATEHANDLE, SPWT_LEXICAL,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use crate::engine::EngineCommand;

const CLIP_RULE_ID: u32 = 1;
const TRIGGER_COOLDOWN: Duration = Duration::from_secs(5);
const SP_GETWHOLEPHRASE: u32 = 0xFFFF_FFFF;

#[inline]
fn spfei(event_ord: i32) -> u64 {
    (1u64 << (event_ord as u64))
        | (1u64 << (SPEI_RESERVED1.0 as u64))
        | (1u64 << (SPEI_RESERVED2.0 as u64))
}

/// Lightweight native Windows SAPI 5.4 voice trigger listener.
/// Runs only while Instant Replay is enabled (0% CPU & 0 MB RAM when idle).
pub struct VoiceListenerHandle {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
    pub status: Arc<RwLock<String>>,
    pub last_heard: Arc<RwLock<Option<String>>>,
}

impl VoiceListenerHandle {
    pub fn start(
        phrases: Vec<String>,
        min_confidence: f32,
        cmd_tx: Sender<EngineCommand>,
        egui_ctx: EguiContext,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let status = Arc::new(RwLock::new("Starting...".to_string()));
        let status_clone = Arc::clone(&status);
        let last_heard = Arc::new(RwLock::new(None));
        let last_heard_clone = Arc::clone(&last_heard);

        let handle = thread::Builder::new()
            .name("rustclip-voice".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                if let Err(err) = run_voice_loop(
                    phrases,
                    min_confidence,
                    stop_clone,
                    status_clone.clone(),
                    last_heard_clone,
                    cmd_tx,
                    egui_ctx,
                ) {
                    let msg = format!("Unavailable ({:#})", err);
                    log::warn!("Voice clip listener error: {}", msg);
                    *status_clone.write() = msg;
                }
                unsafe {
                    CoUninitialize();
                }
            })
            .expect("Failed to spawn voice listener thread");

        Self {
            stop_flag,
            join_handle: Some(handle),
            status,
            last_heard,
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for VoiceListenerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Sets up two SEPARATE grammars on `reco_ctx`:
/// 1. Command CFG grammar (`id = 1`) holding the user's trigger phrases (`"clip it"`, `"clip that"`, ...).
/// 2. Optional Dictation grammar (`id = 2`) acting as a conversation sink so normal voice chat
///    isn't forced onto `"clip it"`, while still letting us detect mid-sentence `"yo clip it"`.
fn setup_dual_grammars(
    reco_ctx: &ISpRecoContext,
    phrases: &[String],
) -> Result<(ISpRecoGrammar, Option<ISpRecoGrammar>)> {
    let cmd_grammar = unsafe { reco_ctx.CreateGrammar(1) }
        .context("SAPI CreateGrammar(command) failed")?;
    let mut initial_state = SPSTATEHANDLE::default();
    let rule_attrs = (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32;

    unsafe {
        cmd_grammar.GetRule(
            w!("clip_cmd"),
            CLIP_RULE_ID,
            rule_attrs,
            true,
            &mut initial_state,
        )?;
    }

    let sep = w!(" ");
    for phrase in phrases {
        let wide: Vec<u16> = phrase
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            cmd_grammar.AddWordTransition(
                initial_state,
                SPSTATEHANDLE::default(),
                PCWSTR(wide.as_ptr()),
                sep,
                SPWT_LEXICAL,
                1.0,
                std::ptr::null(),
            )?;
        }
    }

    unsafe {
        cmd_grammar.Commit(0)?;
        cmd_grammar.SetRuleState(w!("clip_cmd"), std::ptr::null_mut(), SPRS_ACTIVE)?;
    }

    // Separate grammar object for dictation so it never interferes with the CFG command rule.
    let dict_grammar = match unsafe { reco_ctx.CreateGrammar(2) } {
        Ok(dg) => {
            if unsafe { dg.LoadDictation(PCWSTR::null(), SPLO_STATIC) }.is_ok() {
                if unsafe { dg.SetDictationState(SPRS_ACTIVE) }.is_ok() {
                    Some(dg)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Err(_) => None,
    };

    Ok((cmd_grammar, dict_grammar))
}

fn run_voice_loop(
    phrases: Vec<String>,
    min_confidence: f32,
    stop_flag: Arc<AtomicBool>,
    status: Arc<RwLock<String>>,
    last_heard: Arc<RwLock<Option<String>>>,
    cmd_tx: Sender<EngineCommand>,
    egui_ctx: EguiContext,
) -> Result<()> {
    let recognizer: ISpRecognizer =
        unsafe { CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER) }
            .context("SAPI in-proc recognizer unavailable")?;

    // Bind default microphone token in shared mode so it coexists with WASAPI & Discord.
    let audio_cat: ISpObjectTokenCategory =
        unsafe { CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_ALL) }
            .context("Failed to create SPCAT_AUDIOIN category")?;
    unsafe { audio_cat.SetId(SPCAT_AUDIOIN, false) }.context("SetId(SPCAT_AUDIOIN) failed")?;
    let token_id = unsafe { audio_cat.GetDefaultTokenId() }
        .context("No default microphone available for Voice Clip")?;

    let token: ISpObjectToken = unsafe { CoCreateInstance(&SpObjectToken, None, CLSCTX_ALL) }
        .context("Failed to create audio input token")?;
    let set_id_res = unsafe { token.SetId(PCWSTR::null(), PCWSTR(token_id.0), false) };
    unsafe {
        CoTaskMemFree(Some(token_id.0 as *const c_void));
    }
    set_id_res.context("Failed to bind default microphone token")?;

    let mic_name = read_token_friendly_name(&token).unwrap_or_else(|| "Default Mic".to_string());

    // Instantiate ISpAudio explicitly when supported so SAPI opens the live mic stream immediately.
    let mut audio_raw: *mut c_void = std::ptr::null_mut();
    let bound_audio = unsafe {
        token.CreateInstance(
            None::<&IUnknown>,
            CLSCTX_ALL.0,
            &ISpAudio::IID,
            &mut audio_raw,
        )
    };
    if bound_audio.is_ok() && !audio_raw.is_null() {
        let audio: ISpAudio = unsafe { ISpAudio::from_raw(audio_raw) };
        let audio_unk: IUnknown = audio.cast()?;
        unsafe { recognizer.SetInput(&audio_unk, true) }
            .context("SAPI SetInput(ISpAudio) failed")?;
    } else {
        let token_unk: IUnknown = token.cast()?;
        unsafe { recognizer.SetInput(&token_unk, true) }
            .context("SAPI SetInput(default mic) failed")?;
    }

    let reco_ctx = unsafe { recognizer.CreateRecoContext() }
        .context("SAPI CreateRecoContext failed")?;

    unsafe {
        reco_ctx.SetNotifyWin32Event()?;
        let interest = spfei(SPEI_RECOGNITION.0);
        reco_ctx.SetInterest(interest, interest)?;
    }

    let (_cmd_grammar, _dict_grammar) = setup_dual_grammars(&reco_ctx, &phrases)?;

    unsafe { recognizer.SetRecoState(SPRST_ACTIVE_ALWAYS) }
        .context("SAPI SetRecoState failed")?;

    let summary = phrases
        .iter()
        .map(|p| format!("\"{}\"", p))
        .collect::<Vec<_>>()
        .join(", ");
    *status.write() = format!("Listening ({}) · Mic: {}", summary, mic_name);
    egui_ctx.request_repaint();
    log::info!(
        "Voice clip listener active: {} | mic={} | min_conf={:.2}",
        summary,
        mic_name,
        min_confidence
    );

    let mut last_trigger: Option<Instant> = None;

    while !stop_flag.load(Ordering::Relaxed) {
        let _ = unsafe { reco_ctx.WaitForNotifyEvent(250) };
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        loop {
            let mut ev = windows::Win32::Media::Speech::SPEVENT::default();
            let mut fetched = 0u32;
            let res = unsafe { reco_ctx.GetEvents(1, &mut ev, &mut fetched) };
            if res.is_err() || fetched == 0 {
                break;
            }

            let event_id = ev._bitfield & 0xFFFF;
            let param_type = (ev._bitfield >> 16) & 0xFFFF;

            if event_id == SPEI_RECOGNITION.0
                && param_type == SPET_LPARAM_IS_OBJECT.0
                && ev.lParam.0 != 0
            {
                let reco_result: ISpRecoResult =
                    unsafe { ISpRecoResult::from_raw(ev.lParam.0 as *mut c_void) };

                if let Some((rule_id, conf, text)) = read_recognition_result(&reco_result) {
                    let display = format!("\"{}\" ({:.0}%)", text, (conf.clamp(0.0, 1.0)) * 100.0);
                    *last_heard.write() = Some(display);

                    let matched = should_trigger_clip(rule_id, &text, conf, &phrases, min_confidence);
                    if matched {
                        let cooldown_ok = last_trigger
                            .map(|t| t.elapsed() >= TRIGGER_COOLDOWN)
                            .unwrap_or(true);
                        if cooldown_ok {
                            last_trigger = Some(Instant::now());
                            log::info!(
                                "Voice trigger fired: rule={} text='{}' conf={:.2}",
                                rule_id,
                                text,
                                conf
                            );
                            let _ = cmd_tx.send(EngineCommand::SaveClip { duration_secs: None });
                            egui_ctx.request_repaint();
                        } else {
                            log::debug!("Voice trigger ignored (cooldown active)");
                        }
                    } else {
                        log::debug!(
                            "Voice heard (no trigger): rule={} text='{}' conf={:.2}",
                            rule_id,
                            text,
                            conf
                        );
                    }
                }
            } else if ev.lParam.0 != 0 {
                if param_type == SPET_LPARAM_IS_OBJECT.0 {
                    let _obj: IUnknown =
                        unsafe { IUnknown::from_raw(ev.lParam.0 as *mut c_void) };
                } else if param_type == SPET_LPARAM_IS_POINTER.0
                    || param_type == SPET_LPARAM_IS_STRING.0
                {
                    unsafe {
                        CoTaskMemFree(Some(ev.lParam.0 as *const c_void));
                    }
                }
            }
        }
    }

    log::info!("Voice clip listener stopped");
    Ok(())
}

fn read_recognition_result(reco_result: &ISpRecoResult) -> Option<(u32, f32, String)> {
    let phrase_ptr = unsafe { reco_result.GetPhrase() }.ok()?;
    if phrase_ptr.is_null() {
        return None;
    }
    let rule = unsafe { (*phrase_ptr).Base.Rule };
    let rule_id = rule.ulId;
    let mut conf = rule.SREngineConfidence;
    unsafe {
        CoTaskMemFree(Some(phrase_ptr as *const c_void));
    }
    if conf < 0.0 {
        conf = 0.0;
    }

    let mut text_pwstr = PWSTR::null();
    let text = if unsafe {
        reco_result.GetText(SP_GETWHOLEPHRASE, SP_GETWHOLEPHRASE, true, &mut text_pwstr, None)
    }
    .is_ok()
        && !text_pwstr.is_null()
    {
        let s = unsafe { text_pwstr.to_string() }.unwrap_or_default();
        unsafe {
            CoTaskMemFree(Some(text_pwstr.0 as *const c_void));
        }
        s.trim().to_string()
    } else {
        String::new()
    };

    Some((rule_id, conf, text))
}

fn read_token_friendly_name(token: &ISpObjectToken) -> Option<String> {
    let pwstr = unsafe { token.GetStringValue(PCWSTR::null()) }.ok()?;
    if pwstr.is_null() {
        return None;
    }
    let s = unsafe { pwstr.to_string() }.ok();
    unsafe {
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
    }
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn normalize_words(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim_end().to_string()
}

/// Decides whether a SAPI recognition event should trigger saving a clip.
/// - Standalone command rule matches (`rule_id == CLIP_RULE_ID`) trigger at `min_confidence`.
/// - Dictation matches (e.g. `"yo clip it"`) trigger if any phrase appears on word boundaries
///   with a slightly relaxed confidence floor.
pub fn should_trigger_clip(
    rule_id: u32,
    text: &str,
    confidence: f32,
    phrases: &[String],
    min_confidence: f32,
) -> bool {
    if rule_id == CLIP_RULE_ID && confidence >= min_confidence {
        return true;
    }

    let norm_text = normalize_words(text);
    if norm_text.is_empty() {
        return false;
    }
    let padded_text = format!(" {} ", norm_text);
    let dict_threshold = (min_confidence - 0.12).max(0.28);

    if confidence >= dict_threshold {
        for p in phrases {
            let norm_p = normalize_words(p);
            if !norm_p.is_empty() {
                let needle = format!(" {} ", norm_p);
                if padded_text.contains(&needle) {
                    return true;
                }
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Speech::{ISpStream, SpStream, SPFM_OPEN_READONLY};

    #[test]
    fn trigger_matching_handles_standalone_and_sentence() {
        let phrases = vec!["clip it".to_string(), "clip that".to_string()];

        // Direct command grammar match
        assert!(should_trigger_clip(CLIP_RULE_ID, "clip it", 0.85, &phrases, 0.48));
        assert!(!should_trigger_clip(CLIP_RULE_ID, "clip it", 0.20, &phrases, 0.48));

        // Mid-sentence dictation match
        assert!(should_trigger_clip(0, "Yo, clip it!", 0.55, &phrases, 0.48));
        assert!(should_trigger_clip(0, "oh clip that please", 0.40, &phrases, 0.48));

        // Word-boundary safety & normal voice chat
        assert!(!should_trigger_clip(0, "nice shot push B site", 0.90, &phrases, 0.48));
        assert!(!should_trigger_clip(0, "paperclip item", 0.90, &phrases, 0.48));
    }

    fn recognize_wav_file(path: &std::path::Path, phrases: &[String]) -> Option<(u32, f32, String)> {
        let recognizer: ISpRecognizer =
            unsafe { CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER) }
                .expect("SpInprocRecognizer failed");
        let stream: ISpStream =
            unsafe { CoCreateInstance(&SpStream, None, CLSCTX_ALL) }.expect("SpStream failed");
        let wide: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            stream
                .BindToFile(PCWSTR(wide.as_ptr()), SPFM_OPEN_READONLY, None, None, 0)
                .expect("BindToFile failed");
            let stream_unk: IUnknown = stream.cast().unwrap();
            recognizer
                .SetInput(&stream_unk, true)
                .expect("SetInput(stream) failed");
        }

        let reco_ctx = unsafe { recognizer.CreateRecoContext() }.expect("CreateRecoContext failed");
        unsafe {
            reco_ctx.SetNotifyWin32Event().expect("SetNotifyWin32Event failed");
            let interest = spfei(SPEI_RECOGNITION.0);
            reco_ctx.SetInterest(interest, interest).expect("SetInterest failed");
        }

        let (_cmd_g, _dict_g) = setup_dual_grammars(&reco_ctx, phrases).expect("setup_dual_grammars failed");
        unsafe { recognizer.SetRecoState(SPRST_ACTIVE_ALWAYS).expect("SetRecoState failed") };

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let _ = unsafe { reco_ctx.WaitForNotifyEvent(250) };
            let mut ev = windows::Win32::Media::Speech::SPEVENT::default();
            let mut fetched = 0u32;
            if unsafe { reco_ctx.GetEvents(1, &mut ev, &mut fetched) }.is_ok() && fetched > 0 {
                let event_id = ev._bitfield & 0xFFFF;
                let param_type = (ev._bitfield >> 16) & 0xFFFF;
                if event_id == SPEI_RECOGNITION.0
                    && param_type == SPET_LPARAM_IS_OBJECT.0
                    && ev.lParam.0 != 0
                {
                    let rr: ISpRecoResult =
                        unsafe { ISpRecoResult::from_raw(ev.lParam.0 as *mut c_void) };
                    return read_recognition_result(&rr);
                }
            }
        }
        None
    }

    #[test]
    #[ignore]
    fn live_sapi_recognizes_clip_it() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }

        // Also print the active SAPI default microphone friendly name on this PC.
        if let Ok(cat) = unsafe {
            CoCreateInstance::<_, ISpObjectTokenCategory>(&SpObjectTokenCategory, None, CLSCTX_ALL)
        } {
            if unsafe { cat.SetId(SPCAT_AUDIOIN, false) }.is_ok() {
                if let Ok(id) = unsafe { cat.GetDefaultTokenId() } {
                    let id_str = unsafe { id.to_string() }.unwrap_or_default();
                    if let Ok(tok) =
                        unsafe { CoCreateInstance::<_, ISpObjectToken>(&SpObjectToken, None, CLSCTX_ALL) }
                    {
                        let _ = unsafe { tok.SetId(PCWSTR::null(), PCWSTR(id.0), false) };
                        let name = read_token_friendly_name(&tok).unwrap_or_default();
                        println!("SAPI Default Mic: '{}' ({})", name, id_str);
                    }
                    unsafe { CoTaskMemFree(Some(id.0 as *const c_void)) };
                }
            }
        }

        let phrases = vec!["clip it".to_string(), "clip that".to_string()];
        let tmp = std::env::temp_dir();

        let cases = [
            ("rc_voice_clipit.wav", true),
            ("rc_voice_yo_clipit.wav", true),
            ("rc_voice_chat.wav", false),
        ];

        for (file, expected) in cases {
            let path = tmp.join(file);
            assert!(path.exists(), "Missing temp test WAV {:?}", path);
            let res = recognize_wav_file(&path, &phrases);
            println!("Case {} (expect trigger={}): {:?}", file, expected, res);
            let triggered = res
                .as_ref()
                .map(|(rid, conf, txt)| should_trigger_clip(*rid, txt, *conf, &phrases, 0.48))
                .unwrap_or(false);
            assert_eq!(triggered, expected, "Mismatch for {}", file);
        }

        unsafe { CoUninitialize() };
    }
}

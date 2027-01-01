use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui::Context as EguiContext;
use parking_lot::RwLock;
use windows::core::{w, Interface, IUnknown, PCWSTR};
use windows::Win32::Media::Speech::{
    ISpObjectToken, ISpObjectTokenCategory, ISpRecoResult, ISpRecognizer, SpInprocRecognizer,
    SpObjectToken, SpObjectTokenCategory, SPCAT_AUDIOIN, SPEI_RECOGNITION, SPEI_RESERVED1,
    SPEI_RESERVED2, SPET_LPARAM_IS_OBJECT, SPET_LPARAM_IS_POINTER, SPET_LPARAM_IS_STRING,
    SPPHRASE, SPRAF_Active, SPRAF_TopLevel, SPRST_ACTIVE_ALWAYS, SPRS_ACTIVE, SPSTATEHANDLE,
    SPWT_LEXICAL, SPLO_STATIC,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use crate::engine::EngineCommand;

const CLIP_RULE_ID: u32 = 1;
const TRIGGER_COOLDOWN: Duration = Duration::from_secs(5);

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

fn run_voice_loop(
    phrases: Vec<String>,
    min_confidence: f32,
    stop_flag: Arc<AtomicBool>,
    status: Arc<RwLock<String>>,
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

    let token_unk: IUnknown = token.cast()?;
    unsafe { recognizer.SetInput(&token_unk, true) }
        .context("SAPI SetInput(default mic) failed")?;

    let reco_ctx = unsafe { recognizer.CreateRecoContext() }
        .context("SAPI CreateRecoContext failed")?;

    unsafe {
        reco_ctx.SetNotifyWin32Event()?;
        let interest = spfei(SPEI_RECOGNITION.0);
        reco_ctx.SetInterest(interest, interest)?;
    }

    let grammar = unsafe { reco_ctx.CreateGrammar(1) }.context("SAPI CreateGrammar failed")?;
    let mut initial_state = SPSTATEHANDLE::default();
    let rule_attrs = (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32;

    unsafe {
        grammar.GetRule(
            w!("clip_cmd"),
            CLIP_RULE_ID,
            rule_attrs,
            true,
            &mut initial_state,
        )?;
    }

    let sep = w!(" ");
    for phrase in &phrases {
        let wide: Vec<u16> = phrase
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            grammar.AddWordTransition(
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
        grammar.Commit(0)?;
        grammar.SetRuleState(w!("clip_cmd"), std::ptr::null_mut(), SPRS_ACTIVE)?;
    }

    // Best-effort dictation sink rule: absorbs ordinary voice chat so SAPI doesn't
    // force random speech onto the "clip it" command phrase.
    unsafe {
        if grammar.LoadDictation(PCWSTR::null(), SPLO_STATIC).is_ok() {
            let _ = grammar.SetDictationState(SPRS_ACTIVE);
        }
    }

    unsafe { recognizer.SetRecoState(SPRST_ACTIVE_ALWAYS) }
        .context("SAPI SetRecoState failed")?;

    let summary = phrases
        .iter()
        .map(|p| format!("\"{}\"", p))
        .collect::<Vec<_>>()
        .join(", ");
    *status.write() = format!("Listening ({})", summary);
    egui_ctx.request_repaint();
    log::info!("Voice clip listener active: {} (min_conf={:.2})", summary, min_confidence);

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
                // `GetEvents` AddRef'd the object in `lParam`; reconstructing transfers ownership so it Releases cleanly.
                let reco_result: ISpRecoResult =
                    unsafe { ISpRecoResult::from_raw(ev.lParam.0 as *mut c_void) };

                if let Ok(phrase_ptr) = unsafe { reco_result.GetPhrase() } {
                    if !phrase_ptr.is_null() {
                        let rule = unsafe { (*phrase_ptr).Base.Rule };
                        let rule_id = rule.ulId;
                        let conf = rule.SREngineConfidence;
                        unsafe {
                            CoTaskMemFree(Some(phrase_ptr as *const c_void));
                        }

                        if rule_id == CLIP_RULE_ID && conf >= min_confidence {
                            let cooldown_ok = last_trigger
                                .map(|t| t.elapsed() >= TRIGGER_COOLDOWN)
                                .unwrap_or(true);
                            if cooldown_ok {
                                last_trigger = Some(Instant::now());
                                log::info!("Voice trigger fired (confidence={:.2})", conf);
                                let _ = cmd_tx.send(EngineCommand::SaveClip { duration_secs: None });
                                egui_ctx.request_repaint();
                            } else {
                                log::debug!("Voice trigger ignored (cooldown active)");
                            }
                        }
                    }
                }
            } else {
                // Clean up any non-recognition event payload per SAPI SpClearEvent contract.
                if ev.lParam.0 != 0 {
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
    }

    log::info!("Voice clip listener stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn live_sapi_voice_init() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let recognizer: ISpRecognizer =
            unsafe { CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER) }
                .expect("CoCreateInstance(SpInprocRecognizer) failed");

        let audio_cat: ISpObjectTokenCategory =
            unsafe { CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_ALL) }
                .expect("SpObjectTokenCategory failed");
        unsafe { audio_cat.SetId(SPCAT_AUDIOIN, false) }.expect("SetId failed");
        let token_id = unsafe { audio_cat.GetDefaultTokenId() }.expect("GetDefaultTokenId failed");
        let token: ISpObjectToken = unsafe { CoCreateInstance(&SpObjectToken, None, CLSCTX_ALL) }
            .expect("SpObjectToken failed");
        let set_res = unsafe { token.SetId(PCWSTR::null(), PCWSTR(token_id.0), false) };
        unsafe { CoTaskMemFree(Some(token_id.0 as *const c_void)) };
        set_res.expect("token.SetId failed");

        let unk: IUnknown = token.cast().unwrap();
        unsafe { recognizer.SetInput(&unk, true) }.expect("SetInput failed");

        let reco_ctx = unsafe { recognizer.CreateRecoContext() }.expect("CreateRecoContext failed");
        unsafe {
            reco_ctx.SetNotifyWin32Event().expect("SetNotifyWin32Event failed");
            let interest = spfei(SPEI_RECOGNITION.0);
            reco_ctx.SetInterest(interest, interest).expect("SetInterest failed");
        }

        let grammar = unsafe { reco_ctx.CreateGrammar(1) }.expect("CreateGrammar failed");
        let mut initial_state = SPSTATEHANDLE::default();
        let rule_attrs = (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32;
        unsafe {
            grammar
                .GetRule(w!("clip_cmd"), CLIP_RULE_ID, rule_attrs, true, &mut initial_state)
                .expect("GetRule failed");
            let phrase: Vec<u16> = "clip it".encode_utf16().chain(std::iter::once(0)).collect();
            grammar
                .AddWordTransition(
                    initial_state,
                    SPSTATEHANDLE::default(),
                    PCWSTR(phrase.as_ptr()),
                    w!(" "),
                    SPWT_LEXICAL,
                    1.0,
                    std::ptr::null(),
                )
                .expect("AddWordTransition failed");
            grammar.Commit(0).expect("Commit failed");
            grammar
                .SetRuleState(w!("clip_cmd"), std::ptr::null_mut(), SPRS_ACTIVE)
                .expect("SetRuleState failed");
            let dictation_ok = grammar.LoadDictation(PCWSTR::null(), SPLO_STATIC).is_ok();
            println!("SAPI dictation sink loaded: {}", dictation_ok);
            if dictation_ok {
                let _ = grammar.SetDictationState(SPRS_ACTIVE);
            }
            recognizer.SetRecoState(SPRST_ACTIVE_ALWAYS).expect("SetRecoState failed");
            let _ = reco_ctx.WaitForNotifyEvent(250);
        }

        println!("SAPI 5.4 live voice init OK! SPPHRASE size = {}", std::mem::size_of::<SPPHRASE>());
        drop(grammar);
        drop(reco_ctx);
        drop(recognizer);
        unsafe { CoUninitialize() };
    }
}

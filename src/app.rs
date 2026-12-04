// v0.12.1: проверка синхронизации пользовательского словаря при пересборке
use crate::audio::capture::AudioCapture;
use crate::audio::processor::AudioProcessor;
use crate::commands::executor::{CommandAction, CommandExecutor};
use crate::config::Config;

use crate::download;
use crate::input::hotkeys::HotkeyListener;
use crate::input::inserter::TextInserter;
use crate::lang;
use crate::stt::engine::WhisperEngine;
use crate::text::fix_text;
use crate::text::user_dict::UserDict;
use crate::ui::tray::TrayManager;
use crossbeam_channel::{Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum AppCommand {
    StartRecording,
    StopRecording,
    ChangeMic { name: String, index: usize },
    ChangeModel(String),
    ToggleGpu(bool),
    ToggleVad,
    ToggleWake,
    OpenSettings,
    CopyLastText,
    ReloadDictionary,
    ReloadCommands,
    ToggleMathMode,
    RecordingResult(String),
    AddUserEntry { wrong: String, correct: String },
    EditUserDict,
    AddHallEntry { phrase: String },
    EditHallDict,
    TranscribeFile(String),
    SubtitleFile(String),
    ApplyConfig(Box<Config>),
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AppState {
    Idle,
    Recording,
    Processing,
}

fn chunk_energy(samples: &[f32]) -> f32 {
    if samples.is_empty() { return 0.0; }
    samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32
}

pub struct App {
    state: AppState,
    config: Config,
    user_dict: UserDict,
    insert_tx: crossbeam_channel::Sender<String>,
    executor: CommandExecutor,
    _hotkey: Option<HotkeyListener>,
    audio: Option<AudioCapture>,
    /// Клоны отправителей аудио — нужны, чтобы перезапустить захват
    /// на другом микрофоне без пересоздания приёмников (процессор, wake).
    capture_txs: Vec<mpsc::Sender<Vec<f32>>>,
    recording: Arc<AtomicBool>,
    audio_buf: Arc<Mutex<Vec<f32>>>,
    vad_enabled: Arc<AtomicBool>,
    whisper_tx: Sender<Vec<f32>>,
    cmd_tx: Sender<AppCommand>,
    cmd_rx: Receiver<AppCommand>,
    settings_process: Option<std::process::Child>,
    /// Последний распознанный текст — для пункта трея «Копировать последнее»
    last_text: String,
    transcriber: Arc<Mutex<WhisperEngine>>,
    detector: Arc<Mutex<WhisperEngine>>,
}

impl App {
    pub fn new(mut config: Config) -> Self {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (whisper_tx, whisper_rx) = crossbeam_channel::unbounded::<Vec<f32>>();

        // Локализация — до трея, чтобы меню читало правильные строки
        lang::load_locale(&config.language);

        // Способ вставки текста: auto / clipboard / typing
        crate::input::inserter::set_insert_mode(&config.insert_mode);

        // Трей
        let recording = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let tray_rec = recording.clone();
        let tray_ready = ready.clone();
        #[cfg(not(target_os = "macos"))]
        {
            let tray_tx = cmd_tx.clone();
            std::thread::Builder::new()
                .name("tray".into())
                .spawn(move || {
                    let tray = TrayManager::new(tray_tx, tray_rec, tray_ready);
                    tray.run();
                })
                .ok();
        }
        #[cfg(target_os = "macos")]
        {
            let _tray = TrayManager::new(cmd_tx.clone(), tray_rec, tray_ready);
        }

        let mut executor = CommandExecutor::new();
        if let Some(ref path) = config.commands_path {
            executor.load_commands(path);
        }
        if let Some(ref path) = config.aliases_path {
            executor.load_aliases(path);
        }

        // Whisper — два независимых движка (транскрайбер + детектор)
        let bins_path = if config.engine_mode == "server" && config.detector_mode == "server" {
            // В server-режиме бинарник не нужен — whisper-server запускают движки сами
            config.whisper_bins_path.clone().unwrap_or_default()
        } else {
            match download::ensure_whisper_bins(config.whisper_bins_path.as_deref()) {
                Ok(p) => {
                    if config.whisper_bins_path.as_deref() != Some(&p) {
                        config.whisper_bins_path = Some(p.clone());
                        let _ = config.save();
                    }
                    p
                }
                Err(e) => {
                    log::error!("Whisper binaries: {e}");
                    String::new()
                }
            }
        };
        crate::stt::engine::set_bins_global(if bins_path.is_empty() { None } else { Some(bins_path) });

        let mut trans = WhisperEngine::new();
        trans.set_language(&config.language);
        trans.set_mode(crate::stt::engine::EngineMode::from_str(&config.engine_mode));
        crate::stt::engine::set_keep_wav_global(config.keep_wav);
        crate::stt::engine::set_whisper_timeout(config.whisper_timeout_secs);
        if config.model_path.exists() {
            if let Err(e) = trans.load_model(&config.model_path) {
                log::error!("Транскрайбер: {e}");
            }
        } else {
            log::warn!("Модель не найдена: {}", config.model_path.display());
        }
        if config.engine_mode == "server" && trans.is_loaded() && config.warmup_on_start {
            trans.warmup();
        }
        let transcriber = Arc::new(Mutex::new(trans));

        let mut det = WhisperEngine::new();
        det.set_language(&config.language);
        det.set_mode(crate::stt::engine::EngineMode::from_str(&config.detector_mode));
        if config.detector_model.exists() {
            if let Err(e) = det.load_model(&config.detector_model) {
                log::error!("Детектор: {e}");
            }
            if let Ok(meta) = std::fs::metadata(&config.detector_model) {
                if meta.len() > 500_000_000 {
                    log::warn!("Модель детектора ({}) > 500 МБ. Используйте ggml-small-q8_0.bin для скорости", config.detector_model.display());
                }
            }
        }
        if config.wake_mode && det.is_loaded() && config.warmup_on_start {
            let dummy = vec![0.0f32; 16000];
            match det.detect(&dummy) {
                Ok(t) => log::info!("Прогрев детектора OK: {t:?}"),
                Err(e) => log::info!("Прогрев детектора: {e}"),
            }
        }
        let detector = Arc::new(Mutex::new(det));

        // Начальное состояние для трея
        crate::ui::tray::set_vad_state(config.vad.enabled);
        crate::ui::tray::set_wake_state(config.wake_mode);

        ready.store(true, Ordering::SeqCst);
        log::info!("Готов к работе");

        // Аудио-захват
        let mut audio = AudioCapture::new();
        let devices = AudioCapture::list_devices();
        log::info!("Доступные микрофоны ({}):", devices.len());
        for (name, idx) in &devices {
            log::info!("  [{idx}] {name}");
        }
        if let Some(name) = AudioCapture::default_device_name() {
            log::info!("Системный микрофон по умолчанию: {name}");
        }

        // Выбор устройства: сохранённое в настройках, иначе системное по умолчанию
        let mic_result = match config.mic_name.as_deref() {
            Some(name) => audio.select_device(name, config.mic_index.unwrap_or(0)),
            None => audio.select_default(),
        };
        if let Err(e) = mic_result {
            log::error!("Микрофон: {e}");
        }

        let (audio_tx, audio_rx) = mpsc::channel::<Vec<f32>>();
        let (wake_tx, wake_rx) = mpsc::channel::<Vec<f32>>();
        let mut capture_txs = vec![audio_tx];
        if config.wake_mode {
            capture_txs.push(wake_tx);
        }
        let capture_rate = match audio.start_capture_multi(capture_txs.clone(), config.capture_sample_rate) {
            Ok(rate) => {
                log::info!("Аудио-захват: {rate}Hz");
                Some(rate)
            }
            Err(e) => {
                log::error!("Аудио-захват: {e}");
                None
            }
        };

        let sample_rate = audio.sample_rate;
        if let Ok(mut t) = transcriber.lock() {
            t.set_input_rate(sample_rate);
        }
        if let Ok(mut d) = detector.lock() {
            d.set_input_rate(sample_rate);
        }

        // Сохраняем частоту захвата, если подобрали новую
        if capture_rate != config.capture_sample_rate {
            config.capture_sample_rate = capture_rate;
            let _ = config.save();
        }

        // Push-to-talk: накопление + VAD (автостоп)
        let audio_buf: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let vad_enabled = Arc::new(AtomicBool::new(config.vad.enabled));
        AudioProcessor::spawn(
            audio_rx,
            cmd_tx.clone(),
            recording.clone(),
            audio_buf.clone(),
            vad_enabled.clone(),
            sample_rate,
            config.vad.threshold,
            config.vad.silence_duration_secs,
            config.vad.start_timeout_secs,
        );

        // Whisper worker: транскрибация PTT + retry pending
        let cmd_tx_w = cmd_tx.clone();
        let ts = transcriber.clone();
        std::thread::Builder::new()
            .name("whisper".into())
            .spawn(move || {
                let pending_path = || {
                    std::env::current_exe()
                        .ok().and_then(|p| p.parent().map(|p| p.join("wavs").join("pending.raw")))
                        .unwrap_or_else(|| std::path::PathBuf::from("wavs\\pending.raw"))
                };

                loop {
                    // ── retry pending ──
                    let pp = pending_path();
                    if pp.exists() {
                        // Удаляем старый pending (старше 5 минут)
                        let is_stale = std::fs::metadata(&pp).ok()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.elapsed().ok())
                            .map(|e| e.as_secs() > 300)
                            .unwrap_or(false);
                        if is_stale {
                            log::info!("Pending: старше 5 минут, удалён");
                            let _ = std::fs::remove_file(&pp);
                            crate::ui::tray::set_recovering(false);
                        } else {
                        log::info!("Pending: найден {}", pp.display());
                        crate::ui::tray::set_recovering(true);

                        let mut attempt: u64 = 0;
                        loop {
                            attempt += 1;
                            // Пауза растёт 3→4→5→...→10, на 10 потолок
                            let delay = (2u64 + attempt).min(10);

                            // Ждём с возможностью прерывания от новой записи
                            match whisper_rx.recv_timeout(std::time::Duration::from_secs(delay)) {
                                Ok(new_samples) => {
                                    log::info!("Pending: новая запись, транскрибирую...");
                                    let result = ts.lock().unwrap().transcribe(&new_samples);
                                    match result {
                                        Ok(text) => {
                                            let _ = cmd_tx_w.send(AppCommand::RecordingResult(text));
                                        }
                                        Err(e) => {
                                            log::warn!("Whisper: {e}");
                                            ts.lock().unwrap().stop_server();
                                        }
                                    }
                                    // pending.raw остаётся — retry на следующем цикле
                                    break;
                                }
                                Err(_) => {} // таймаут — пробуем retry
                            }

                            // Ретрай pending
                            match crate::stt::engine::load_pending(&pp) {
                                Ok((pending_samples, pending_rate)) => {
                                    let mut engine = ts.lock().unwrap();
                                    let saved_rate = engine.input_rate();
                                    engine.set_input_rate(pending_rate);
                                    match engine.transcribe(&pending_samples) {
                                        Ok(text) => {
                                            engine.set_input_rate(saved_rate);
                                            log::info!("Pending: ✅ распознан — «{text}»");
                                            let _ = cmd_tx_w.send(AppCommand::RecordingResult(text));
                                            let _ = std::fs::remove_file(&pp);
                                            log::info!("Pending: файл удалён, восстановление завершено");
                                            crate::ui::tray::set_recovering(false);
                                            break;
                                        }
                                        Err(e) => {
                                            engine.set_input_rate(saved_rate);
                                            log::warn!("Pending: ❌ попытка {}, повтор через {}с — {e}", attempt, delay);
                                        }
                                    }
                                }
                                Err(e) => {
                                    log::warn!("Pending: повреждён — {e}, удаляю");
                                    let _ = std::fs::remove_file(&pp);
                                    crate::ui::tray::set_recovering(false);
                                    break;
                                }
                            }
                            }
                        }
                    }

                    // ── новая запись ──
                    let samples = match whisper_rx.recv() {
                        Ok(s) => s,
                        Err(_) => break,
                    };
                    if samples.len() < 24000 {
                        log::warn!("Короткое аудио ({} сэмплов)", samples.len());
                        let _ = cmd_tx_w.send(AppCommand::RecordingResult(String::new()));
                        continue;
                    }
                    let energy = chunk_energy(&samples);
                    if energy < 0.00005 {
                        log::warn!("Тишина ({:.6}) — отбрасываю", energy);
                        let _ = cmd_tx_w.send(AppCommand::RecordingResult(String::new()));
                        continue;
                    }

                    // Транскрибация в отдельном потоке с гарантированным таймаутом
                    let ts_clone = ts.clone();
                    let samples_clone = samples.clone();
                    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();

                    let _ = std::thread::Builder::new()
                        .name("transcribe".into())
                        .spawn(move || {
                            let result = ts_clone.lock().unwrap().transcribe(&samples_clone);
                            let _ = tx.send(result);
                        });

                    let timeout = crate::stt::engine::WHISPER_TIMEOUT_SECS.load(std::sync::atomic::Ordering::SeqCst);
                    match rx.recv_timeout(std::time::Duration::from_secs(timeout)) {
                        Ok(Ok(text)) => {
                            // Сервер работал — сразу ретраим pending, если есть
                            let pp = pending_path();
                            if pp.exists() {
                                match crate::stt::engine::load_pending(&pp) {
                                    Ok((pending_samples, pending_rate)) => {
                                        log::info!("Pending: сервер жив, пробую распознать...");
                                        let mut engine = ts.lock().unwrap();
                                        let saved_rate = engine.input_rate();
                                        engine.set_input_rate(pending_rate);
                                        match engine.transcribe(&pending_samples) {
                                            Ok(pending_text) => {
                                                engine.set_input_rate(saved_rate);
                                                log::info!("Pending: ✅ распознан — «{pending_text}»");
                                                let _ = cmd_tx_w.send(AppCommand::RecordingResult(pending_text));
                                                let _ = std::fs::remove_file(&pp);
                                                crate::ui::tray::set_recovering(false);
                                            }
                                            Err(e) => {
                                                engine.set_input_rate(saved_rate);
                                                log::warn!("Pending: ❌ — {e}");
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        log::warn!("Pending: повреждён — {e}, удаляю");
                                        let _ = std::fs::remove_file(&pp);
                                    }
                                }
                            }
                            crate::ui::tray::set_recovering(false);
                            let _ = cmd_tx_w.send(AppCommand::RecordingResult(text));
                        }
                        Ok(Err(e)) => {
                            log::warn!("Whisper: ошибка — {e}");
                            ts.lock().unwrap().stop_server();
                            let pp = pending_path();
                            let rate = ts.lock().unwrap().input_rate();
                            if let Err(we) = crate::stt::engine::save_pending(&pp, &samples, rate) {
                                log::error!("Pending: не удалось сохранить — {we}");
                            } else {
                                log::info!("Pending: сохранено {} сэмплов ({}Hz) → {}", samples.len(), rate, pp.display());
                            }
                            crate::ui::tray::set_recovering(true);
                            log::info!("TRAY: включён режим восстановления (hourglass)");
                            log::info!("Pending: state = Idle, хоткей разблокирован, retry на следующем цикле");
                            let _ = cmd_tx_w.send(AppCommand::RecordingResult(String::new()));
                        }
                        Err(_) => {
                            // Таймаут — поток ВИСИТ, ts.lock() трогать НЕЛЬЗЯ!
                            log::error!("Whisper: таймаут {}с — сервер не ответил", timeout);

                            log::info!("Server: убиваю по PID/порту...");
                            crate::stt::engine::kill_server_global();

                            let pp = pending_path();
                            log::info!("Pending: сохраняю {} сэмплов...", samples.len());
                            if let Err(we) = crate::stt::engine::save_pending(&pp, &samples, 48000) {
                                log::error!("Pending: не удалось сохранить — {we}");
                            } else {
                                log::info!("Pending: сохранено {} сэмплов (48000Hz) → {}", samples.len(), pp.display());
                            }

                            crate::ui::tray::set_recovering(true);
                            log::info!("TRAY: включён режим восстановления (hourglass)");
                            log::info!("Pending: state = Idle, хоткей разблокирован, retry на следующем цикле (когда отвиснет старый поток)");
                            let _ = cmd_tx_w.send(AppCommand::RecordingResult(String::new()));
                        }
                    }
                }
            })
            .ok();

        // Wake word детекция (опционально)
        if config.wake_mode && detector.lock().unwrap().is_loaded() {
            let cmd_tx_d = cmd_tx.clone();
            let wake_words_c = config.wake_words.clone();
            let det = detector.clone();
            let ts = transcriber.clone();

            std::thread::Builder::new()
                .name("wake".into())
                .spawn(move || {
                    let mut ring = Vec::new();
                    let mut awaiting = false;
                    let mut cmd_buf: Vec<f32> = Vec::new();
                    let chunk_sz = sample_rate as usize / 2;

                    while let Ok(chunk) = wake_rx.recv() {
                        ring.extend_from_slice(&chunk);
                        if ring.len() < chunk_sz { continue; }

                        let energy = chunk_energy(&ring);
                        let test: Vec<f32> = ring.drain(..chunk_sz).collect();

                        if awaiting {
                            cmd_buf.extend_from_slice(&test);
                            if energy < 0.001 {
                                let samples = std::mem::take(&mut cmd_buf);
                                if samples.len() >= 16000 {
                                    let text = ts.lock().unwrap()
                                        .transcribe(&samples).unwrap_or_default();
                                    let _ = cmd_tx_d.send(AppCommand::RecordingResult(text));
                                }
                                awaiting = false;
                            }
                            continue;
                        }

                        if energy < 0.002 { continue; }
                        if let Ok(text) = det.lock().unwrap().detect(&test) {
                            if wake_words_c.iter().any(|w| text.to_lowercase().contains(w)) {
                                log::info!("Wake word: {text}");
                                awaiting = true;
                                cmd_buf.clear();
                                cmd_buf.extend_from_slice(&test);
                            }
                        }
                    }
                })
                .ok();

            log::info!("Голосовая активация: {:?}", config.wake_words);
        }

        // Хоткей — синхронизируем начальное состояние VAD
        crate::input::hotkeys::set_vad_enabled(config.vad.enabled);
        let hotkey = HotkeyListener::new(cmd_tx.clone(), config.trigger.button.clone());

        // Insertion thread — изолирует clipboard от main loop
        let (insert_tx, insert_rx) = crossbeam_channel::unbounded::<String>();
        let _ = std::thread::Builder::new()
            .name("inserter".into())
            .spawn(move || {
                let inserter = TextInserter::new();
                while let Ok(text) = insert_rx.recv() {
                    inserter.insert_text(&text);
                }
            });

        // Словарь
        let user_dict = UserDict::new();
        if let Some(ref path) = config.user_dict_path {
            user_dict.load(path);
        }

        // Кастомные фразы галлюцинаций
        let h_path = crate::config::dicts_path().join("hallucinations.txt");
        crate::text::load_custom_phrases(&h_path);

        Self {
            state: AppState::Idle,
            config,
            user_dict,
            insert_tx,
            executor,
            _hotkey: Some(hotkey),
            audio: Some(audio),
            capture_txs,
            recording,
            audio_buf,
            vad_enabled,
            whisper_tx,
            cmd_tx,
            cmd_rx,
            settings_process: None,
            last_text: String::new(),
            transcriber: transcriber.clone(),
            detector: detector.clone(),
        }
    }

    #[allow(dead_code)]
    pub fn cmd_tx(&self) -> crossbeam_channel::Sender<AppCommand> {
        self.cmd_tx.clone()
    }

    pub fn run(mut self) {
        log::info!("VoxMiM запущен");
        loop {
            // Проверяем pipe-сигнал каждые 500ms
            match self.cmd_rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(cmd) => {
                    if !self.handle_command(cmd) {
                        break;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if crate::pipe::check_and_clear() {
                        self.reload_config();
                    }
                    self.check_settings_exit();
                }
                Err(_) => break,
            }
        }
        // Даём трей-потоку время удалить иконку
        std::thread::sleep(std::time::Duration::from_millis(200));
        log::info!("VoxMiM завершён");
    }

    fn handle_command(&mut self, cmd: AppCommand) -> bool {
        match cmd {
            AppCommand::StartRecording => { self.on_start(); true }
            AppCommand::StopRecording => { self.on_stop(); true }
            AppCommand::RecordingResult(text) => { self.on_result(&text); true }
            AppCommand::OpenSettings => { self.on_open_settings(); true }
            AppCommand::CopyLastText => { self.on_copy_last_text(); true }
            AppCommand::ToggleVad => {
                self.config.vad.enabled = !self.config.vad.enabled;
                self.vad_enabled.store(self.config.vad.enabled, Ordering::SeqCst);
                crate::input::hotkeys::set_vad_enabled(self.config.vad.enabled);
                crate::ui::tray::set_vad_state(self.config.vad.enabled);
                let _ = self.config.save();
                log::info!("Автостоп: {}", if self.config.vad.enabled { "вкл" } else { "выкл" });
                true
            }
            AppCommand::ToggleWake => {
                self.config.wake_mode = !self.config.wake_mode;
                crate::ui::tray::set_wake_state(self.config.wake_mode);
                let _ = self.config.save();
                log::info!("Голосовая активация: {}", if self.config.wake_mode { "вкл" } else { "выкл" });
                true
            }
            AppCommand::ToggleMathMode => {
                self.config.math_mode = !self.config.math_mode;
                let _ = self.config.save();
                log::info!("Math Mode: {}", if self.config.math_mode { "вкл" } else { "выкл" });
                true
            }
            AppCommand::AddUserEntry { wrong, correct } => {
                self.user_dict.add_entry(&wrong, &correct);
                log::info!("Добавлено в словарь: «{wrong}» → «{correct}»");
                true
            }
            AppCommand::ApplyConfig(cfg) => {
                let old_lang = self.config.language.clone();
                let old_vad = self.config.vad.enabled;
                let old_wake = self.config.wake_mode;

                self.config = *cfg;
                let _ = self.config.save();

                if self.config.vad.enabled != old_vad {
                    self.vad_enabled
                        .store(self.config.vad.enabled, Ordering::SeqCst);
                    crate::input::hotkeys::set_vad_enabled(self.config.vad.enabled);
                    crate::ui::tray::set_vad_state(self.config.vad.enabled);
                }
                if self.config.wake_mode != old_wake {
                    crate::ui::tray::set_wake_state(self.config.wake_mode);
                }
                if self.config.language != old_lang {
                    crate::lang::load_locale(&self.config.language);
                }
                log::info!("Applied: engine_mode={}, trailing_space={}, lang={}, dark={}",
                    self.config.engine_mode,
                    self.config.text_fix.trailing_space,
                    self.config.language,
                    self.config.dark_mode);
                true
            }
            AppCommand::EditUserDict => { self.on_edit_user_dict(); true }
            AppCommand::AddHallEntry { phrase } => {
                if !phrase.trim().is_empty() {
                    crate::text::hallucinations::add_custom_phrase(&phrase);
                }
                true
            }
            AppCommand::TranscribeFile(ref path) => { self.on_transcribe_file(path); true }
            AppCommand::SubtitleFile(ref path) => { self.on_subtitle_file(path); true }
            AppCommand::EditHallDict => { self.on_edit_hall_dict(); true }
            AppCommand::Quit => {
                crate::ui::tray::request_exit();
                false
            }
            _ => { log::debug!("Команда: {:?}", cmd); true }
        }
    }

    fn on_open_settings(&mut self) {
        // Если процесс настроек ещё жив — не запускаем второй
        if let Some(ref mut child) = self.settings_process {
            match child.try_wait() {
                Ok(None) => {
                    log::info!("Окно настроек уже открыто");
                    return;
                }
                _ => {} // процесс завершился, можно запустить новый
            }
        }
        // Запускаем отдельное приложение настроек
        let settings_name = if cfg!(target_os = "windows") { "voxmim-settings.exe" } else { "voxmim-settings" };
        let settings_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.join(settings_name)))
            .unwrap_or_else(|| std::path::PathBuf::from(settings_name));
        if settings_exe.exists() {
            match std::process::Command::new(&settings_exe).spawn() {
                Ok(child) => {
                    self.settings_process = Some(child);
                    log::info!("Открыто окно настроек (отдельное приложение)");
                }
                Err(e) => log::error!("Не удалось запустить настройки: {e}"),
            }
        }
    }

    fn check_settings_exit(&mut self) {
        if let Some(ref mut child) = self.settings_process {
            if let Ok(Some(_)) = child.try_wait() {
                self.settings_process = None;
                log::info!("Закрыто окно настроек (отдельное приложение)");
            }
        }
    }

    /// Пункт трея «Копировать последнее»: последний распознанный текст — в буфер обмена.
    fn on_copy_last_text(&self) {
        let title = crate::lang::t("notify.copy_last.title");
        if self.last_text.is_empty() {
            log::info!("Копировать последнее: текста ещё нет");
            crate::ui::tray::notify(&title, &crate::lang::t("notify.copy_last.empty"));
            return;
        }
        let chars = self.last_text.chars().count();
        match TextInserter::set_clipboard_text(&self.last_text) {
            Ok(()) => {
                log::info!("Последний текст скопирован в буфер ({chars} символов)");
                let text = format!(
                    "{} ({} {})",
                    crate::lang::t("notify.copy_last.done"),
                    chars,
                    crate::lang::t("notify.copy_last.chars"),
                );
                crate::ui::tray::notify(&title, &text);
            }
            Err(e) => {
                log::error!("Копировать последнее: {e}");
                crate::ui::tray::notify(
                    &title,
                    &format!("{}: {e}", crate::lang::t("notify.copy_last.error")),
                );
            }
        }
    }

    fn open_editor(path: &std::path::Path) -> Result<(), std::io::Error> {
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("notepad.exe")
                .arg(path)
                .spawn()
                .map(|_| ())
        }
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .args(["-a", "TextEdit", path.to_str().unwrap_or("")])
                .spawn()
                .map(|_| ())
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            std::process::Command::new("xdg-open")
                .arg(path)
                .spawn()
                .map(|_| ())
        }
    }

    fn on_edit_hall_dict(&self) {
        let path = crate::config::dicts_path().join("hallucinations.txt");
        if !path.exists() {
            if let Err(e) = std::fs::write(&path, "субтитры создавал\nпродолжение следует\n") {
                log::error!("Не удалось создать hallucinations.txt: {e}");
                return;
            }
        }
        match Self::open_editor(&path) {
            Ok(_) => log::info!("Открыт hallucinations.txt в редакторе"),
            Err(e) => log::error!("Не удалось открыть редактор: {e}"),
        }
    }

    fn on_edit_user_dict(&self) {
        let path = self.user_dict.path();
        if path.as_os_str().is_empty() {
            log::warn!("Путь пользовательского словаря не задан");
            return;
        }
        if !path.exists() {
            if let Err(e) = std::fs::write(&path, "{}") {
                log::error!("Не удалось создать user_dict.json: {e}");
                return;
            }
        }
        match Self::open_editor(&path) {
            Ok(_) => log::info!("Открыт user_dict.json в редакторе"),
            Err(e) => log::error!("Не удалось открыть редактор: {e}"),
        }
    }

    fn on_start(&mut self) {
        if self.state == AppState::Recording {
            // VAD tap-режим: повторный Insert = принудительная остановка
            if self.vad_enabled.load(Ordering::SeqCst) {
                log::info!("▶ Принудительная остановка");
                self.force_stop();
            }
            return;
        }
        if self.state != AppState::Idle { return; }
        self.state = AppState::Recording;
        self.recording.store(true, Ordering::SeqCst);
        let _ = self.audio_buf.lock().unwrap().clear();
        log::info!("▶ Запись началась");
    }

    fn force_stop(&mut self) {
        crate::input::hotkeys::reset_recording_state();
        self.state = AppState::Processing;
        self.recording.store(false, Ordering::SeqCst);
        let samples = {
            let mut buf = self.audio_buf.lock().unwrap();
            std::mem::take(&mut *buf)
        };
        if samples.len() >= 16000 {
            let _ = self.whisper_tx.send(samples);
        } else {
            self.state = AppState::Idle;
        }
    }

    fn on_stop(&mut self) {
        crate::input::hotkeys::reset_recording_state();
        if self.state != AppState::Recording { return; }
        self.state = AppState::Processing;
        self.recording.store(false, Ordering::SeqCst);

        let samples = {
            let mut buf = self.audio_buf.lock().unwrap();
            std::mem::take(&mut *buf)
        };

        log::info!("⏹ Записано ({} сэмплов)", samples.len());
        if samples.len() < 24000 {
            log::warn!("Слишком короткая запись");
            self.state = AppState::Idle;
            return;
        }
        let energy = chunk_energy(&samples);
        if energy < 0.00005 {
            log::warn!("Тишина ({:.6}) — отбрасываю", energy);
            self.state = AppState::Idle;
            return;
        }

        let _ = self.whisper_tx.send(samples);
    }

    fn on_result(&mut self, text: &str) {
        // Игнорируем устаревший результат, если уже началась новая запись
        if self.state == AppState::Recording { return; }
        let text = text.trim();
        if text.is_empty() {
            self.state = AppState::Idle;
            return;
        }

        let fixed = fix_text(text, &self.config.text_fix, &self.user_dict);
        log::info!("📝 {fixed}");

        if let Some(action) = self.executor.try_execute(&fixed, self.config.command_max_words) {
            self.execute_action(action);
            self.state = AppState::Idle;
            return;
        }

        if self.config.math_mode {
            let math = crate::commands::math::convert_math(&fixed);
            if math != fixed {
                let _ = self.insert_tx.send(math.clone());
                self.last_text = math;
                self.state = AppState::Idle;
                return;
            }
        }

        let _ = self.insert_tx.send(fixed.clone());
        self.last_text = fixed;
        self.state = AppState::Idle;
    }

    fn execute_action(&self, action: &CommandAction) {
        match action {
            CommandAction::Paste(t) => { let _ = self.insert_tx.send(t.clone()); },
            CommandAction::Hotkey(v) => log::info!("Хоткей: {v}"),
            CommandAction::MouseMove(v) => log::info!("Мышь: {v}"),
            CommandAction::MouseClick(v) => log::info!("Клик: {v}"),
            CommandAction::MouseScroll(v) => log::info!("Скролл: {v}"),
            CommandAction::MouseScrollMax(v) => log::info!("Скролл макс: {v}"),
            CommandAction::MouseMonitor(v) => log::info!("Монитор: {v}"),
            CommandAction::MouseContinuous(v) => log::info!("Движение: {v}"),
            CommandAction::MouseStop => log::info!("Стоп"),
            CommandAction::FocusSwitch => log::info!("Фокус"),
            CommandAction::FocusSave => log::info!("Сохранить фокус"),
            CommandAction::Grid(v) => log::info!("Сетка: {v}"),
            CommandAction::GridZoom(v) => log::info!("Уточнение: {v}"),
            CommandAction::SelectionMore => log::info!("Больше"),
            CommandAction::SelectionLess => log::info!("Меньше"),
            CommandAction::ToggleMathMode(e) => {
                if *e != self.config.math_mode {
                    let _ = self.cmd_tx.send(AppCommand::ToggleMathMode);
                }
            }
            CommandAction::TranscribeFile(_) | CommandAction::SubtitleFile(_) => {
                log::info!("Команда файла обрабатывается через трей-меню, не через голос");
            }
            CommandAction::None => {}
        }
    }

    fn on_transcribe_file(&self, path: &str) {
        let p = std::path::PathBuf::from(path);
        if !p.exists() {
            log::error!("TranscribeFile: файл не найден — {path}");
            self.notify_transcribe_error();
            return;
        }
        log::info!("TranscribeFile: распознаю {path}");
        let model = self.config.model_path.clone();
        if !model.exists() {
            log::error!("TranscribeFile: модель не найдена — {}", model.display());
            self.notify_transcribe_error();
            return;
        }
        let lang = self.config.language.clone();
        let text = std::thread::scope(|s| {
            s.spawn(|| {
                crate::stt::engine::transcribe_audio_file(&p, &model, &lang)
            }).join().ok()
        }).and_then(|r| r.ok());
        match text {
            Some(t) => {
                let fixed = crate::text::fix_text(&t, &self.config.text_fix, &self.user_dict);
                self.save_transcribed(&p, &fixed);
            }
            None => {
                log::error!("TranscribeFile: ❌ ошибка");
                self.notify_transcribe_error();
            }
        }
    }

    /// Результат распознавания файла: в буфер обмена и в .txt рядом с исходником.
    /// В активное окно НЕ вставляем — пользователь сам решает, куда и когда вставить.
    fn save_transcribed(&self, source: &std::path::Path, text: &str) {
        use crate::lang::t;
        let title = t("notify.transcribe.title");
        let trimmed = text.trim();
        if trimmed.is_empty() {
            log::info!("TranscribeFile: речь не распознана");
            crate::ui::tray::notify(&title, &t("notify.transcribe.empty"));
            return;
        }

        let txt_path = text_output_path(source);
        let file_name = txt_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let chars = trimmed.chars().count();
        let saved = match std::fs::write(&txt_path, trimmed) {
            Ok(()) => {
                log::info!("TranscribeFile: ✅ текст сохранён — {}", txt_path.display());
                true
            }
            Err(e) => {
                log::error!("TranscribeFile: не удалось сохранить {}: {e}", txt_path.display());
                false
            }
        };

        let copied = match crate::input::inserter::TextInserter::set_clipboard_text(trimmed) {
            Ok(()) => true,
            Err(e) => {
                log::error!("TranscribeFile: буфер обмена: {e}");
                false
            }
        };

        let body = match (copied, saved) {
            (true, true) => format!(
                "{}\n{}: {chars} · {}: {file_name}",
                t("notify.transcribe.copied"),
                t("notify.transcribe.chars"),
                t("notify.transcribe.saved")
            ),
            (true, false) => format!("{}\n{}: {chars}", t("notify.transcribe.copied"), t("notify.transcribe.chars")),
            _ => t("notify.transcribe.buffer_failed"),
        };
        log::info!("TranscribeFile: «{trimmed}»");
        crate::ui::tray::notify(&title, &body);
    }

    fn notify_transcribe_error(&self) {
        crate::ui::tray::notify(
            &crate::lang::t("notify.transcribe.title"),
            &crate::lang::t("notify.transcribe.error"),
        );
    }

    fn on_subtitle_file(&self, path: &str) {
        let p = std::path::Path::new(path);
        if !p.exists() {
            log::error!("SubtitleFile: файл не найден — {path}");
            return;
        }
        log::info!("SubtitleFile: создаю субтитры из {path}");
        let model = &self.config.model_path;
        if !model.exists() {
            log::error!("SubtitleFile: модель не найдена — {}", model.display());
            return;
        }
        let lang = self.config.language.clone();
        let fmt = self.config.subtitle_format.clone();
        let p = p.to_path_buf();
        let model = model.to_path_buf();
        let done = std::thread::scope(|s| {
            s.spawn(|| {
                crate::stt::engine::subtitle_audio_file(&p, &model, &lang, &fmt)
            }).join().ok()
        });
        let title = crate::lang::t("notify.subtitle.title");
        match done {
            Some(Ok(())) => {
                let file = p.with_extension(if fmt == "vtt" { "vtt" } else { "srt" });
                let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                crate::ui::tray::notify(
                    &title,
                    &format!("{}: {name}", crate::lang::t("notify.subtitle.saved")),
                );
            }
            _ => crate::ui::tray::notify(&title, &crate::lang::t("notify.subtitle.error")),
        }
    }

    /// Сменить микрофон на лету: остановить поток и открыть выбранный заново.
    fn switch_microphone(&mut self, name: Option<String>) {
        let txs = self.capture_txs.clone();
        let Some(audio) = self.audio.as_mut() else { return };

        audio.stop();
        let result = match name.as_deref() {
            Some(n) => audio.select_device(n, 0),
            None => audio.select_default(),
        };
        if let Err(e) = result {
            log::error!("Смена микрофона: {e}");
            return;
        }

        let preferred = self.config.capture_sample_rate;
        match audio.start_capture_multi(txs, preferred) {
            Ok(rate) => {
                if self.config.capture_sample_rate != Some(rate) {
                    self.config.capture_sample_rate = Some(rate);
                    let _ = self.config.save();
                }
                if let Ok(mut t) = self.transcriber.lock() {
                    t.set_input_rate(rate);
                }
                if let Ok(mut d) = self.detector.lock() {
                    d.set_input_rate(rate);
                }
                log::info!("Микрофон переключён, захват {rate} Гц");
            }
            Err(e) => log::error!("Аудио-захват после смены микрофона: {e}"),
        }
    }

    fn reload_config(&mut self) {
        let new_cfg = Config::load();
        let old = self.config.clone();
        self.config = new_cfg;

        // Валидация моделей: несовместимую модель не принимаем —
        // возвращаем прежнюю модель в конфиг и показываем сообщение
        if old.model_path != self.config.model_path {
            if let Err(e) = self.transcriber.lock().unwrap().load_model(&self.config.model_path) {
                log::error!("Модель не подходит: {e}");
                self.config.model_path = old.model_path.clone();
                if let Err(save_err) = self.config.save() {
                    log::error!("Не удалось вернуть прежнюю модель в конфиг: {save_err}");
                }
                show_model_error(&self.config.model_path.display().to_string());
            }
        }
        if old.detector_model != self.config.detector_model {
            if let Err(e) = self.detector.lock().unwrap().load_model(&self.config.detector_model) {
                log::error!("Модель детектора не подходит: {e}");
                self.config.detector_model = old.detector_model.clone();
                if let Err(save_err) = self.config.save() {
                    log::error!("Не удалось вернуть прежнюю модель детектора в конфиг: {save_err}");
                }
                show_model_error(&self.config.detector_model.display().to_string());
            }
        }

        if self.config.vad.enabled != old.vad.enabled {
            crate::ui::tray::set_vad_state(self.config.vad.enabled);
            self.vad_enabled.store(self.config.vad.enabled, Ordering::SeqCst);
            crate::input::hotkeys::set_vad_enabled(self.config.vad.enabled);
        }
        if old.mic_name != self.config.mic_name {
            let mic = self.config.mic_name.clone();
            self.switch_microphone(mic);
        }
        if self.config.language != old.language {
            crate::lang::load_locale(&self.config.language);
        }

        let mut changes = Vec::new();
        if old.mic_name != self.config.mic_name {
            changes.push(format!("mic={:?}→{:?}", old.mic_name, self.config.mic_name));
        }
        if old.engine_mode != self.config.engine_mode {
            crate::stt::engine::set_engine_mode_server(self.config.engine_mode == "server");
            changes.push(format!("engine_mode={}→{}", old.engine_mode, self.config.engine_mode));
        }
        if old.detector_mode != self.config.detector_mode {
            changes.push(format!("detector_mode={}→{}", old.detector_mode, self.config.detector_mode));
        }
        if old.use_gpu != self.config.use_gpu {
            changes.push(format!("use_gpu={}→{}", old.use_gpu, self.config.use_gpu));
        }
        if old.wake_mode != self.config.wake_mode {
            crate::ui::tray::set_wake_state(self.config.wake_mode);
            changes.push(format!("wake_mode={}→{}", old.wake_mode, self.config.wake_mode));
        }
        if old.vad.enabled != self.config.vad.enabled {
            changes.push(format!("vad.enabled={}→{}", old.vad.enabled, self.config.vad.enabled));
        }
        if (old.vad.threshold - self.config.vad.threshold).abs() > f32::EPSILON {
            changes.push(format!("vad.threshold={:.3}→{:.3}", old.vad.threshold, self.config.vad.threshold));
        }
        if old.vad.silence_duration_secs != self.config.vad.silence_duration_secs {
            changes.push(format!("vad.timeout={:.1}→{:.1}", old.vad.silence_duration_secs, self.config.vad.silence_duration_secs));
        }
        if old.text_fix.trailing_space != self.config.text_fix.trailing_space {
            changes.push(format!("trail={}→{}", old.text_fix.trailing_space, self.config.text_fix.trailing_space));
        }
        if old.text_fix.fix_hallucinations != self.config.text_fix.fix_hallucinations {
            changes.push(format!("fix_hallucinations={}→{}", old.text_fix.fix_hallucinations, self.config.text_fix.fix_hallucinations));
        }
        if old.text_fix.fix_user_dict != self.config.text_fix.fix_user_dict {
            changes.push(format!("fix_user_dict={}→{}", old.text_fix.fix_user_dict, self.config.text_fix.fix_user_dict));
        }
        if old.text_fix.fix_repetitions != self.config.text_fix.fix_repetitions {
            changes.push(format!("fix_repetitions={}→{}", old.text_fix.fix_repetitions, self.config.text_fix.fix_repetitions));
        }
        if old.text_fix.fix_punctuation != self.config.text_fix.fix_punctuation {
            changes.push(format!("fix_punctuation={}→{}", old.text_fix.fix_punctuation, self.config.text_fix.fix_punctuation));
        }
        if old.math_mode != self.config.math_mode {
            changes.push(format!("math_mode={}→{}", old.math_mode, self.config.math_mode));
        }
        if old.noise_filter_enabled != self.config.noise_filter_enabled {
            changes.push(format!("noise_filter={}→{}", old.noise_filter_enabled, self.config.noise_filter_enabled));
        }
        if old.insert_mode != self.config.insert_mode {
            crate::input::inserter::set_insert_mode(&self.config.insert_mode);
            changes.push(format!("insert_mode={}→{}", old.insert_mode, self.config.insert_mode));
        }
        if old.warmup_on_start != self.config.warmup_on_start {
            changes.push(format!("warmup={}→{}", old.warmup_on_start, self.config.warmup_on_start));
        }
        if old.show_result != self.config.show_result {
            changes.push(format!("show_result={}→{}", old.show_result, self.config.show_result));
        }
        if old.log_enabled != self.config.log_enabled {
            changes.push(format!("log_enabled={}→{}", old.log_enabled, self.config.log_enabled));
        }
        if old.dark_mode != self.config.dark_mode {
            changes.push(format!("dark_mode={}→{}", old.dark_mode, self.config.dark_mode));
        }
        if old.language != self.config.language {
            changes.push(format!("language={}→{}", old.language, self.config.language));
        }
        if old.command_max_words != self.config.command_max_words {
            changes.push(format!("cmd_max_words={}→{}", old.command_max_words, self.config.command_max_words));
        }
        if old.model_path != self.config.model_path {
            changes.push(format!("model_path={}→{}", old.model_path.display(), self.config.model_path.display()));
        }
        if old.detector_model != self.config.detector_model {
            changes.push(format!("detector_model={}→{}", old.detector_model.display(), self.config.detector_model.display()));
        }
        if old.keep_wav != self.config.keep_wav {
            crate::stt::engine::set_keep_wav_global(self.config.keep_wav);
            changes.push(format!("keep_wav={}→{}", old.keep_wav, self.config.keep_wav));
        }
        if old.whisper_timeout_secs != self.config.whisper_timeout_secs {
            crate::stt::engine::set_whisper_timeout(self.config.whisper_timeout_secs);
            changes.push(format!("whisper_timeout={}→{}", old.whisper_timeout_secs, self.config.whisper_timeout_secs));
        }
        if old.whisper_bins_path != self.config.whisper_bins_path {
            crate::stt::engine::set_bins_global(self.config.whisper_bins_path.clone());
            changes.push(format!("whisper_bins={:?}→{:?}", old.whisper_bins_path, self.config.whisper_bins_path));
        }

        let engine_changed = old.whisper_bins_path != self.config.whisper_bins_path
            || old.engine_mode != self.config.engine_mode
            || old.detector_mode != self.config.detector_mode
            || old.model_path != self.config.model_path
            || old.detector_model != self.config.detector_model
            || old.language != self.config.language;

        if changes.is_empty() {
            log::info!("Настройки перезагружены (без изменений)");
        } else if engine_changed {
            crate::ui::tray::set_recovering(true);
            log::info!("Перезагружаем (иконка мигает): {}", changes.join(", "));
            let transcriber = self.transcriber.clone();
            let detector = self.detector.clone();
            let restart_wake = self.config.wake_mode;
            // Перезапуск в фоновом потоке: главный цикл не блокируется,
            // иконка мигает всё время, пока идёт перезагрузка
            std::thread::Builder::new()
                .name("reload".into())
                .spawn(move || {
                    let mut errors = Vec::new();
                    if let Ok(t) = transcriber.lock() {
                        if let Err(e) = t.restart() {
                            errors.push(format!("транскрайбер: {e}"));
                        }
                    }
                    if restart_wake {
                        if let Ok(d) = detector.lock() {
                            if let Err(e) = d.restart() {
                                errors.push(format!("детектор: {e}"));
                            }
                        }
                    }
                    crate::ui::tray::set_recovering(false);
                    if errors.is_empty() {
                        log::info!("Перезагрузка завершена. Готов к работе");
                    } else {
                        log::error!("Ошибка перезагрузки: {}", errors.join("; "));
                    }
                })
                .ok();
        } else {
            log::info!("Настройки применены: {}", changes.join(", "));
        }
    }
}

/// Модальное окно об ошибке модели (Windows). На других платформах — лог.
fn show_model_error(model: &str) {
    let title = crate::lang::t("dialog.model_invalid.title");
    let message = format!(
        "{}\n\n{}",
        crate::lang::t("dialog.model_invalid.message"),
        model
    );
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
        let title_utf16: Vec<u16> = format!("{title}\0").encode_utf16().collect();
        let message_utf16: Vec<u16> = format!("{message}\0").encode_utf16().collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                message_utf16.as_ptr(),
                title_utf16.as_ptr(),
                MB_OK | MB_ICONWARNING,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        log::error!("Модель не подходит (показ окна не поддерживается): {message}");
    }
}

/// Куда сохраняется распознанный текст: рядом с исходником, с расширением .txt.
fn text_output_path(source: &std::path::Path) -> std::path::PathBuf {
    source.with_extension("txt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_text_output_path() {
        assert_eq!(
            text_output_path(std::path::Path::new("C:\\audio\\запись.mp3")),
            std::path::PathBuf::from("C:\\audio\\запись.txt")
        );
        assert_eq!(
            text_output_path(std::path::Path::new("/tmp/voice.ogg")),
            std::path::PathBuf::from("/tmp/voice.txt")
        );
    }

    /// App для тестов: server-режим (без скачивания бинарников),
    /// без wake-режима, модели не существуют — распознавание не запускается.
    fn test_app() -> App {
        let mut cfg = Config::default();
        cfg.engine_mode = "server".to_string();
        cfg.detector_mode = "server".to_string();
        cfg.wake_mode = false;
        cfg.vad.enabled = false;
        cfg.model_path = std::path::PathBuf::from("no-model.bin");
        cfg.detector_model = std::path::PathBuf::from("no-detector.bin");
        cfg.whisper_bins_path = Some(std::env::temp_dir().to_string_lossy().to_string());
        cfg.commands_path = None;
        cfg.aliases_path = None;
        cfg.user_dict_path = None;
        App::new(cfg)
    }

    fn fill_buffer(app: &App, samples: Vec<f32>) {
        *app.audio_buf.lock().unwrap() = samples;
    }

    #[test]
    fn test_chunk_energy() {
        assert_eq!(chunk_energy(&[]), 0.0);
        assert_eq!(chunk_energy(&[0.0, 0.0, 0.0]), 0.0);
        assert!((chunk_energy(&[0.5, 0.5]) - 0.25).abs() < f32::EPSILON);
        assert!((chunk_energy(&[0.1, -0.1]) - 0.01).abs() < f32::EPSILON);
    }

    #[test]
    fn test_start_recording_transitions_to_recording() {
        let mut app = test_app();
        assert_eq!(app.state, AppState::Idle);
        assert!(app.handle_command(AppCommand::StartRecording));
        assert_eq!(app.state, AppState::Recording);
        assert!(app.recording.load(Ordering::SeqCst));
    }

    #[test]
    fn test_start_while_recording_noop_without_vad() {
        let mut app = test_app();
        app.handle_command(AppCommand::StartRecording);
        app.handle_command(AppCommand::StartRecording);
        assert_eq!(app.state, AppState::Recording);
    }

    #[test]
    fn test_stop_short_returns_idle() {
        let mut app = test_app();
        app.handle_command(AppCommand::StartRecording);
        fill_buffer(&app, vec![0.1; 100]);
        app.handle_command(AppCommand::StopRecording);
        assert_eq!(app.state, AppState::Idle);
        assert!(!app.recording.load(Ordering::SeqCst));
    }

    #[test]
    fn test_stop_silence_returns_idle() {
        let mut app = test_app();
        app.handle_command(AppCommand::StartRecording);
        fill_buffer(&app, vec![0.0; 24000]);
        app.handle_command(AppCommand::StopRecording);
        assert_eq!(app.state, AppState::Idle);
    }

    #[test]
    fn test_stop_without_recording_noop() {
        let mut app = test_app();
        app.handle_command(AppCommand::StopRecording);
        assert_eq!(app.state, AppState::Idle);
    }

    #[test]
    fn test_result_ignored_while_recording() {
        let mut app = test_app();
        app.handle_command(AppCommand::StartRecording);
        app.handle_command(AppCommand::RecordingResult("текст".to_string()));
        assert_eq!(app.state, AppState::Recording);
    }

    #[test]
    fn test_empty_result_returns_idle() {
        let mut app = test_app();
        app.handle_command(AppCommand::StartRecording);
        fill_buffer(&app, vec![0.1; 100]);
        app.handle_command(AppCommand::StopRecording);
        assert_eq!(app.state, AppState::Idle);
        app.handle_command(AppCommand::RecordingResult(String::new()));
        assert_eq!(app.state, AppState::Idle);
    }

    #[test]
    fn test_toggle_math_mode_flips_config() {
        let mut app = test_app();
        let before = app.config.math_mode;
        app.handle_command(AppCommand::ToggleMathMode);
        assert_ne!(app.config.math_mode, before);
    }

    #[test]
    fn test_last_text_remembers_recognition_result() {
        let mut app = test_app();
        assert!(app.last_text.is_empty());
        app.handle_command(AppCommand::RecordingResult("привет мир".to_string()));
        assert!(app.last_text.to_lowercase().contains("привет мир"));
    }

    #[test]
    fn test_toggle_vad_flips_config_and_flag() {
        let mut app = test_app();
        let before = app.config.vad.enabled;
        app.handle_command(AppCommand::ToggleVad);
        assert_ne!(app.config.vad.enabled, before);
        assert_eq!(app.vad_enabled.load(Ordering::SeqCst), app.config.vad.enabled);
    }
}

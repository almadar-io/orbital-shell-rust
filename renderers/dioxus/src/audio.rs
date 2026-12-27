use futures_channel::oneshot;
use orbital_core::Value;
use rodio::mixer::Mixer;
use rodio::{Decoder, OutputStream, OutputStreamBuilder, Sink, Source};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{Cursor, Read};
use crate::audio_timeline as timeline;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static COMMANDS: OnceLock<Sender<Command>> = OnceLock::new();

/// A sound std-audio-cue resolved; the host plays it as given.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioPlay {
    pub key: String,
    pub source: String,
    pub volume: f32,
    #[serde(rename = "loop")]
    pub looping: bool,
    pub pool_size: usize,
    pub fade_ms: u64,
}

impl AudioPlay {
    pub fn from_value(value: Option<&Value>) -> Result<Option<Self>, serde_json::Error> {
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(value) => {
                serde_json::from_value(orbital_core::client::helpers::to_json(value)).map(Some)
            }
        }
    }
}

/// An `audio/*` host ask, decoded: what std-audio-cue resolved, the key of a playing sound, or the music fade-out length.
#[derive(Clone, Debug, PartialEq)]
pub enum PortAsk {
    PlaySound(AudioPlay),
    StopSound(Option<String>),
    ChangeMusic(AudioPlay),
    StopMusic(u64),
    Schedule(Vec<timeline::Command>),
    Clock,
}

pub fn decode_port(op: &str, args: &[Value]) -> Result<PortAsk, AudioFailure> {
    let play = |op: &str| {
        match args {
        [value] => AudioPlay::from_value(Some(value))
            .ok()
            .flatten()
            .ok_or_else(|| AudioFailure::invalid(format!("{op} takes one resolved AudioPlay {{ key, source, volume, loop, poolSize, fadeMs }}"))),
        _ => Err(AudioFailure::invalid(format!("{op} takes one resolved AudioPlay {{ key, source, volume, loop, poolSize, fadeMs }}"))),
    }
    };
    match op {
        "audio/play-sound" => play(op).map(PortAsk::PlaySound),
        "audio/change-music" => play(op).map(PortAsk::ChangeMusic),
        "audio/stop-sound" => match args {
            [Value::String(key)] if !key.is_empty() => {
                Ok(PortAsk::StopSound(Some(key.to_string())))
            }
            [] => Ok(PortAsk::StopSound(None)),
            _ => Err(AudioFailure::invalid(
                "audio/stop-sound takes a sound key or none",
            )),
        },
        "audio/stop-music" => match args {
            [value] => orbital_core::client::helpers::to_json(value)
                .as_f64()
                .filter(|ms| ms.is_finite() && *ms >= 0.0)
                .map(|ms| PortAsk::StopMusic(ms.round() as u64))
                .ok_or_else(|| {
                    AudioFailure::invalid("audio/stop-music takes one fade length in milliseconds")
                }),
            _ => Err(AudioFailure::invalid(
                "audio/stop-music takes one fade length in milliseconds",
            )),
        },
        "audio/schedule" => {
            let json: Vec<serde_json::Value> = args.iter().map(orbital_core::client::helpers::to_json).collect();
            timeline::decode_commands(&json)
                .map(PortAsk::Schedule)
                .map_err(AudioFailure::from)
        }
        "audio/clock" => match args {
            [] => Ok(PortAsk::Clock),
            _ => Err(AudioFailure::invalid("audio/clock takes no arguments")),
        },
        _ => Err(AudioFailure::unavailable(format!(
            "unsupported native audio host ask `{op}`"
        ))),
    }
}

enum Command {
    HostAsk(String, Vec<Value>, oneshot::Sender<Result<Value, AudioFailure>>),
    Suspend,
    Resume,
}

pub fn suspend() {
    if let Some(sender) = COMMANDS.get() {
        let _ = sender.send(Command::Suspend);
    }
}

pub fn resume() {
    if let Some(sender) = COMMANDS.get() {
        let _ = sender.send(Command::Resume);
    }
}

#[derive(Debug)]
pub struct AudioFailure {
    pub kind: &'static str,
    pub error: String,
}

impl AudioFailure {
    fn invalid(error: impl Into<String>) -> Self {
        Self {
            kind: "invalid",
            error: error.into(),
        }
    }

    fn unavailable(error: impl Into<String>) -> Self {
        Self {
            kind: "unavailable",
            error: error.into(),
        }
    }
}

impl From<timeline::Failure> for AudioFailure {
    fn from(failure: timeline::Failure) -> Self {
        Self {
            kind: failure.kind,
            error: failure.error,
        }
    }
}

impl std::fmt::Display for AudioFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.error)
    }
}

/// Asks the audio worker, which starts with the first ask and opens the output when something is to be heard.
pub fn host_ask(op: String, args: Vec<Value>) -> oneshot::Receiver<Result<Value, AudioFailure>> {
    let (answer, receiver) = oneshot::channel();
    if commands().send(Command::HostAsk(op, args, answer)).is_err() {
        tracing::error!("native audio worker stopped before host ask");
    }
    receiver
}

fn commands() -> Sender<Command> {
    COMMANDS
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel();
            #[allow(clippy::disallowed_methods)] // the audio device worker: host I/O, never a kernel step
            std::thread::Builder::new()
                .name("almadar-native-audio".into())
                .spawn(move || run_audio(receiver))
                .expect("audio worker thread");
            sender
        })
        .clone()
}

type Clip = Decoder<Cursor<Vec<u8>>>;

fn clip(plan: &AudioPlay) -> Result<Clip, AudioFailure> {
    let bytes = load_audio(&plan.source).map_err(AudioFailure::unavailable)?;
    Decoder::try_from(Cursor::new(bytes)).map_err(|error| {
        AudioFailure::invalid(format!("audio decoder rejected `{}`: {error}", plan.key))
    })
}

struct Music {
    key: String,
    volume: f32,
    sink: Sink,
}

struct MusicFade {
    began: Instant,
    duration: Duration,
    paused_at: Option<Instant>,
    outgoing: Option<(Sink, f32)>,
}

/// What the program asked to hear: its one-shots by key and its one music track (the web host's twin is `lib/audio-out.ts`).
#[derive(Default)]
struct Player {
    music: Option<Music>,
    fade: Option<MusicFade>,
    effects: HashMap<String, Vec<Sink>>,
    suspended: bool,
}

impl Player {
    fn plays_track(&self, key: &str) -> bool {
        self.music.as_ref().is_some_and(|music| music.key == key)
    }

    /// The sound an ask needs decoded before anything is played; asking for the track already playing needs none.
    fn clip_for(&self, ask: &PortAsk) -> Result<Option<Clip>, AudioFailure> {
        match ask {
            PortAsk::PlaySound(plan) if !plan.key.is_empty() => clip(plan).map(Some),
            PortAsk::ChangeMusic(plan) if !plan.key.is_empty() && !self.plays_track(&plan.key) => {
                clip(plan).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn sink(&self, output: &Mixer, volume: f32) -> Sink {
        let sink = Sink::connect_new(output);
        sink.set_volume(volume);
        if self.suspended {
            sink.pause();
        }
        sink
    }

    fn play_sound(&mut self, output: &Mixer, plan: &AudioPlay, clip: Clip) {
        let sink = self.sink(output, plan.volume.clamp(0.0, 1.0));
        let voices = self.effects.entry(plan.key.clone()).or_default();
        voices.retain(|voice| !voice.empty());
        if voices.len() >= plan.pool_size.max(1) {
            if plan.looping {
                return;
            }
            voices.remove(0).stop();
        }
        if plan.looping {
            sink.append(clip.repeat_infinite());
        } else {
            sink.append(clip);
        }
        voices.push(sink);
    }

    fn change_music(&mut self, output: &Mixer, plan: &AudioPlay, clip: Option<Clip>) {
        let volume = plan.volume.clamp(0.0, 1.0);
        if let Some(music) = self.music.as_mut().filter(|music| music.key == plan.key) {
            music.volume = volume;
            if self.fade.is_none() {
                music.sink.set_volume(volume);
            }
            return;
        }
        let outgoing = self.music.take().map(|music| {
            let level = music.sink.volume();
            (music.sink, level)
        });
        self.music = clip.map(|clip| {
            let sink = self.sink(output, 0.0);
            sink.append(clip.repeat_infinite());
            Music { key: plan.key.clone(), volume, sink }
        });
        // Dropping an unfinished fade stops the track it was still fading out.
        self.fade = (outgoing.is_some() || self.music.is_some()).then(|| MusicFade {
            began: Instant::now(),
            duration: Duration::from_millis(plan.fade_ms),
            paused_at: self.suspended.then(Instant::now),
            outgoing,
        });
    }

    fn answer(&mut self, output: &Mixer, ask: &PortAsk, clip: Option<Clip>) {
        match ask {
            PortAsk::PlaySound(plan) => {
                if let Some(clip) = clip {
                    self.play_sound(output, plan, clip);
                }
            }
            PortAsk::StopSound(Some(key)) => {
                self.effects.remove(key);
            }
            PortAsk::StopSound(None) => {
                self.effects.clear();
                self.change_music(output, &music_stop(0), None);
            }
            PortAsk::ChangeMusic(plan) => self.change_music(output, plan, clip),
            PortAsk::StopMusic(fade_ms) => self.change_music(output, &music_stop(*fade_ms), None),
            PortAsk::Schedule(_) | PortAsk::Clock => {}
        }
    }

    fn sinks(&self) -> impl Iterator<Item = &Sink> {
        self.music
            .iter()
            .map(|music| &music.sink)
            .chain(self.fade.iter().filter_map(|fade| fade.outgoing.as_ref().map(|(sink, _)| sink)))
            .chain(self.effects.values().flatten())
    }

    fn suspend(&mut self) {
        self.suspended = true;
        self.sinks().for_each(Sink::pause);
        if let Some(fade) = &mut self.fade {
            fade.paused_at.get_or_insert_with(Instant::now);
        }
    }

    fn resume(&mut self) {
        self.suspended = false;
        self.sinks().for_each(Sink::play);
        if let Some(fade) = &mut self.fade {
            if let Some(paused_at) = fade.paused_at.take() {
                fade.began += paused_at.elapsed();
            }
        }
    }

    fn tick(&mut self) {
        let Some(fade) = &self.fade else { return };
        if fade.paused_at.is_some() {
            return;
        }
        let progress = if fade.duration.is_zero() {
            1.0
        } else {
            (fade.began.elapsed().as_secs_f32() / fade.duration.as_secs_f32()).min(1.0)
        };
        if let Some((outgoing, level)) = &fade.outgoing {
            outgoing.set_volume(level * (1.0 - progress));
        }
        if let Some(music) = &self.music {
            music.sink.set_volume(music.volume * progress);
        }
        if progress >= 1.0 {
            self.fade = None;
        }
    }
}

fn music_stop(fade_ms: u64) -> AudioPlay {
    AudioPlay {
        key: String::new(),
        source: String::new(),
        volume: 0.0,
        looping: true,
        pool_size: 1,
        fade_ms,
    }
}

fn load_audio(source: &str) -> Result<Vec<u8>, String> {
    let source = source.to_string();
    if source.starts_with("data:") {
        return timeline::data_url_bytes(&source)
            .ok_or_else(|| "a data: audio source must carry a base64 body".to_string());
    }
    if source.starts_with("http://") || source.starts_with("https://") {
        let response = ureq::get(&source)
            .call()
            .map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        response
            .into_reader()
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        return Ok(bytes);
    }
    if let Some(path) = source.strip_prefix("file://") {
        return std::fs::read(path).map_err(|error| error.to_string());
    }
    let response =
        dioxus_asset_resolver::native::serve_asset(&source).map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "audio asset {source} returned {}",
            response.status()
        ));
    }
    Ok(response.into_body())
}

/// The timeline's voices as one source on the output mixer: it pulls a block of frames at a time under one lock.
struct TimelineSource {
    mixer: Arc<Mutex<timeline::Mixer>>,
    channels: u16,
    rate: u32,
    block: Vec<f32>,
    cursor: usize,
}

impl Iterator for TimelineSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.cursor >= self.block.len() {
            self.block.clear();
            self.block.resize(1024 * self.channels as usize, 0.0);
            if let Ok(mut mixer) = self.mixer.lock() {
                mixer.render(&mut self.block);
            }
            self.cursor = 0;
        }
        let sample = self.block[self.cursor];
        self.cursor += 1;
        Some(sample)
    }
}

impl Source for TimelineSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// `audio/schedule` and `audio/clock` (the web host's twin is `providers/audio-scheduler.ts`): the declared commands on the
/// output's own sample clock, each started source decoded once and kept only while an ask names it.
fn timeline_ask(
    stream: &OutputStream,
    mixer: &mut Option<Arc<Mutex<timeline::Mixer>>>,
    decoded: &mut HashMap<String, timeline::Pcm>,
    op: &str,
    args: &[Value],
) -> Result<Value, AudioFailure> {
    let shared = mixer
        .get_or_insert_with(|| {
            let config = stream.config();
            let shared = Arc::new(Mutex::new(timeline::Mixer::new(
                config.sample_rate(),
                config.channel_count(),
            )));
            stream.mixer().add(TimelineSource {
                mixer: shared.clone(),
                channels: config.channel_count(),
                rate: config.sample_rate(),
                block: Vec::new(),
                cursor: 0,
            });
            shared
        })
        .clone();
    let poisoned = || AudioFailure::unavailable("the native audio timeline stopped");
    match decode_port(op, args)? {
        PortAsk::Clock => {
            let audio = shared.lock().map_err(|_| poisoned())?.clock();
            let wall = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_secs_f64() * 1000.0)
                .map_err(|error| AudioFailure::unavailable(format!("audio/clock: {error}")))?;
            Ok(orbital_core::client::helpers::from_json(serde_json::json!({ "audio": audio, "wall": wall })))
        }
        PortAsk::Schedule(commands) => {
            let named = timeline::sources(&commands);
            for source in &named {
                if decoded.contains_key(source) {
                    continue;
                }
                let bytes = load_audio(source).map_err(|error| AudioFailure::unavailable(format!("audio/schedule: {error}")))?;
                let decoder = Decoder::try_from(Cursor::new(bytes))
                    .map_err(|error| AudioFailure::unavailable(format!("audio/schedule: a source did not decode: {error}")))?;
                let channels = decoder.channels();
                let rate = decoder.sample_rate();
                let samples: Vec<f32> = decoder.collect();
                decoded.insert(source.clone(), timeline::Pcm { samples: Arc::new(samples), channels, rate });
            }
            shared.lock().map_err(|_| poisoned())?.apply(&commands, decoded)?;
            decoded.retain(|source, _| named.contains(source));
            Ok(Value::Null)
        }
        _ => Err(AudioFailure::unavailable(format!("`{op}` is not an audio timeline ask"))),
    }
}

fn output(stream: &mut Option<OutputStream>) -> Result<&OutputStream, AudioFailure> {
    if stream.is_none() {
        let opened = OutputStreamBuilder::open_default_stream()
            .map_err(|error| AudioFailure::unavailable(format!("native audio output unavailable: {error}")))?;
        *stream = Some(opened);
    }
    stream
        .as_ref()
        .ok_or_else(|| AudioFailure::unavailable("native audio output unavailable"))
}

fn player_ask(
    stream: &mut Option<OutputStream>,
    player: &mut Player,
    op: &str,
    args: &[Value],
) -> Result<Value, AudioFailure> {
    let ask = decode_port(op, args)?;
    let clip = player.clip_for(&ask)?;
    player.answer(output(stream)?.mixer(), &ask, clip);
    Ok(Value::Null)
}

fn run_audio(receiver: Receiver<Command>) {
    let mut stream: Option<OutputStream> = None;
    let mut player = Player::default();
    let mut timeline_mixer: Option<Arc<Mutex<timeline::Mixer>>> = None;
    let mut timeline_sources: HashMap<String, timeline::Pcm> = HashMap::new();
    loop {
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(Command::HostAsk(op, args, answer)) => {
                let result = if op == "audio/schedule" || op == "audio/clock" {
                    output(&mut stream).and_then(|stream| {
                        timeline_ask(stream, &mut timeline_mixer, &mut timeline_sources, &op, &args)
                    })
                } else {
                    player_ask(&mut stream, &mut player, &op, &args)
                };
                let _ = answer.send(result);
            }
            Ok(Command::Suspend) => player.suspend(),
            Ok(Command::Resume) => player.resume(),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        player.tick();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(key: &str, source: &str) -> AudioPlay {
        AudioPlay {
            key: key.into(),
            source: source.into(),
            volume: 0.4,
            looping: false,
            pool_size: 3,
            fade_ms: 0,
        }
    }

    fn answered(op: &str, args: Vec<Value>) -> Result<Value, AudioFailure> {
        let mut answer = host_ask(op.into(), args);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(result) = answer.try_recv().expect("the audio worker answers") {
                return result;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("`{op}` was not answered in 10 seconds");
    }

    #[test]
    fn a_sound_and_a_track_are_answered_with_no_component_mounted() {
        let unreadable: Value = serde_json::from_str(
            r#"{"key":"jump","source":"data:text/plain,hello","volume":0,"loop":false,"poolSize":1,"fadeMs":0}"#,
        )
        .unwrap();
        for op in ["audio/play-sound", "audio/change-music"] {
            let failure = answered(op, vec![unreadable.clone()]).unwrap_err();
            assert!(failure.error.contains("base64 body"), "{op}: {}", failure.error);
        }
    }

    #[test]
    fn load_audio_reads_a_base64_data_url_and_refuses_a_data_url_without_one() {
        assert_eq!(load_audio("data:audio/wav;base64,SGVsbG8=").unwrap(), b"Hello".to_vec());
        assert!(load_audio("data:text/plain,hello").is_err());
    }

    #[test]
    fn rendered_plans_decode_from_the_std_audio_cue_props() {
        let value: Value = serde_json::from_str(
            r#"{"key":"jump","source":"/assets/jump.wav","volume":0.4,"loop":false,"poolSize":3,"fadeMs":0}"#,
        )
        .unwrap();
        assert_eq!(
            AudioPlay::from_value(Some(&value)).unwrap(),
            Some(plan("jump", "/assets/jump.wav"))
        );
        assert_eq!(AudioPlay::from_value(None).unwrap(), None);
        let missing: Value = serde_json::from_str(r#"{"key":"jump"}"#).unwrap();
        assert!(AudioPlay::from_value(Some(&missing)).is_err());
    }

    fn tone() -> Clip {
        let samples = 8_000u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8_000u32.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(samples * 2).to_le_bytes());
        wav.resize(44 + samples as usize * 2, 0);
        Decoder::try_from(Cursor::new(wav)).expect("a silent wav decodes")
    }

    fn track(key: &str, volume: f32, fade_ms: u64) -> AudioPlay {
        AudioPlay { volume, looping: true, pool_size: 1, fade_ms, ..plan(key, "") }
    }

    // The mixer below is never connected to a device, so no test is heard.
    #[test]
    fn asking_for_the_playing_track_sets_its_volume_and_another_track_crossfades() {
        let (output, _heard) = rodio::mixer::mixer(1, 8_000);
        let mut player = Player::default();
        player.answer(&output, &PortAsk::ChangeMusic(track("theme", 0.5, 0)), Some(tone()));
        player.tick();
        assert!(player.fade.is_none());
        assert_eq!(player.music.as_ref().unwrap().sink.volume(), 0.5);

        let quieter = PortAsk::ChangeMusic(track("theme", 0.0, 0));
        assert!(player.clip_for(&quieter).unwrap().is_none());
        player.answer(&output, &quieter, None);
        assert!(player.fade.is_none());
        assert_eq!(player.music.as_ref().unwrap().sink.volume(), 0.0);

        player.answer(&output, &PortAsk::ChangeMusic(track("battle", 0.5, 60_000)), Some(tone()));
        assert!(player.plays_track("battle"));
        assert!(player.fade.as_ref().unwrap().outgoing.is_some());
        player.answer(&output, &PortAsk::StopMusic(0), None);
        player.tick();
        assert!(player.music.is_none() && player.fade.is_none());
    }

    #[test]
    fn a_sound_overlaps_itself_up_to_its_pool_and_a_loop_is_not_doubled() {
        let (output, _heard) = rodio::mixer::mixer(1, 8_000);
        let mut player = Player::default();
        for _ in 0..5 {
            player.answer(&output, &PortAsk::PlaySound(plan("swing", "")), Some(tone()));
            player.answer(&output, &PortAsk::PlaySound(track("wind", 1.0, 0)), Some(tone()));
        }
        assert_eq!(player.effects["swing"].len(), 3);
        assert_eq!(player.effects["wind"].len(), 1);
        player.answer(&output, &PortAsk::StopSound(Some("wind".into())), None);
        assert!(!player.effects.contains_key("wind") && player.effects.contains_key("swing"));
    }

    #[test]
    fn a_suspended_player_holds_what_it_plays_and_what_is_asked_meanwhile() {
        let (output, _heard) = rodio::mixer::mixer(1, 8_000);
        let mut player = Player::default();
        player.answer(&output, &PortAsk::PlaySound(plan("swing", "")), Some(tone()));
        player.suspend();
        player.answer(&output, &PortAsk::ChangeMusic(track("theme", 0.5, 0)), Some(tone()));
        player.tick();
        assert!(player.sinks().count() == 2 && player.sinks().all(Sink::is_paused));
        player.resume();
        player.tick();
        assert!(player.sinks().all(|sink| !sink.is_paused()));
        assert_eq!(player.music.as_ref().unwrap().sink.volume(), 0.5);
    }

    #[test]
    fn the_audio_port_takes_the_resolved_play_the_key_or_the_fade_length() {
        let jump: Value = serde_json::from_str(
            r#"{"key":"jump","source":"/assets/jump.wav","volume":0.4,"loop":false,"poolSize":3,"fadeMs":0}"#,
        )
        .unwrap();
        assert_eq!(
            decode_port("audio/play-sound", &[jump.clone()]).unwrap(),
            PortAsk::PlaySound(plan("jump", "/assets/jump.wav"))
        );
        assert_eq!(
            decode_port("audio/change-music", &[jump]).unwrap(),
            PortAsk::ChangeMusic(plan("jump", "/assets/jump.wav"))
        );
        assert_eq!(
            decode_port("audio/stop-sound", &[Value::String("jump".into())]).unwrap(),
            PortAsk::StopSound(Some("jump".into()))
        );
        assert_eq!(
            decode_port("audio/stop-sound", &[]).unwrap(),
            PortAsk::StopSound(None)
        );
        let fade: Value = serde_json::from_str("750").unwrap();
        assert_eq!(
            decode_port("audio/stop-music", &[fade]).unwrap(),
            PortAsk::StopMusic(750)
        );
    }

    #[test]
    fn the_timeline_asks_decode_to_their_commands_and_the_clock_takes_no_argument() {
        let list = orbital_core::client::helpers::from_json(serde_json::json!([{ "stop": { "key": "a", "at": 2 } }]));
        assert_eq!(
            decode_port("audio/schedule", &[list]).unwrap(),
            PortAsk::Schedule(vec![timeline::Command::Stop { key: "a".into(), at: 2.0 }])
        );
        assert_eq!(decode_port("audio/clock", &[]).unwrap(), PortAsk::Clock);
        assert_eq!(decode_port("audio/clock", &[Value::Null]).unwrap_err().kind, "invalid");
        assert_eq!(decode_port("audio/schedule", &[]).unwrap_err().kind, "invalid");
    }

    #[test]
    fn control_a_bare_key_a_partial_play_or_a_stop_without_its_fade_is_refused() {
        assert!(decode_port("audio/play-sound", &[Value::String("jump".into())]).is_err());
        let partial: Value = serde_json::from_str(r#"{"key":"jump","source":"/a.wav"}"#).unwrap();
        assert!(decode_port("audio/change-music", &[partial]).is_err());
        assert!(decode_port("audio/stop-music", &[]).is_err());
        let negative: Value = serde_json::from_str("-5").unwrap();
        assert!(decode_port("audio/stop-music", &[negative]).is_err());
        assert!(decode_port("audio/unknown", &[]).is_err());
    }
}

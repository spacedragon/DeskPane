use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::engine::{EffectiveSyncMode, SyncModePolicy};
use deskpane_protocol::Scene;

/// Privacy-preserving, multi-signal automatic Office / Game / Media mode classifier.
///
/// A Host that detects scenes decides alone (see `use_host`). It knows the foreground
/// application, so none of the local signals below can change its answer. They remain in
/// use for Hosts without that ability, such as Linux Hosts and older versions.
///
/// Signals used (all strictly local; zero keycodes, zero text, zero pixel/content inspection):
/// 1. Interaction intensity: decaying score from pointer displacement, clicks, scroll ticks,
///    keystroke activity count, and explicit `relative_mouse_mode` (game pointer lock).
/// 2. Continuous video cadence: rolling sub-window frame rate and steadiness (rejects static screen
///    and sporadic UI animations).
/// 3. Continuous active audio playback: audio stream running, unmuted, and steady non-silent energy
///    across rolling sub-windows (rejects silent video and isolated notification chimes).
///
/// Hysteresis & anti-flap guarantees:
/// - Only the explicit game pointer lock selects Game in Auto. Ordinary input stays in Office.
/// - Promotion to Media requires ALL signals (quiet interaction + continuous video + continuous audio)
///   sustained continuously for `PROMOTE_DWELL` (4.0 s), plus `POST_DEMOTE_COOLDOWN` (5.0 s).
/// - Playback stop / pause / silence returns to Office after `PLAYBACK_STOP_GRACE` (2.5 s) so
///   brief dramatic pauses in a movie do not cause oscillation.
pub struct ModeClassifier {
    policy: SyncModePolicy,
    effective: EffectiveSyncMode,
    /// Last scene from a Host that detects scenes, `None` for other Hosts.
    host: Option<Scene>,
    relative_mouse_mode: bool,

    // Decaying interaction intensity score
    interaction_score: f64,
    last_decay_at: Option<Instant>,
    last_pointer_norm: Option<(f64, f64)>,
    last_discrete_input_at: Option<Instant>,
    last_strong_input_at: Option<Instant>,
    interaction_started: Option<Instant>,

    // Rolling 0.5 s cadence buckets (8 buckets = 4.0 s window)
    bucket_start: Option<Instant>,
    bucket_video_frames: u32,
    bucket_audio_active_ticks: u32,
    bucket_audio_total_ticks: u32,
    history: VecDeque<CadenceBucket>,

    // Dwell & anti-flap timers
    promote_eligible_since: Option<Instant>,
    playback_stopped_since: Option<Instant>,
    last_demoted_at: Option<Instant>,
    transition_count: u64,
}

impl From<Scene> for EffectiveSyncMode {
    fn from(scene: Scene) -> Self {
        match scene {
            Scene::Office => Self::Office,
            Scene::Game => Self::Game,
            Scene::Media => Self::Media,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CadenceBucket {
    fps: f64,
    audio_active: bool,
}

const BUCKET_DURATION: Duration = Duration::from_millis(500);
const HISTORY_BUCKETS: usize = 8; // 4.0 s rolling window

const INTERACTION_HALF_LIFE_SECS: f64 = 1.0;
const STRONG_INTERACTION_THRESHOLD: f64 = 2.0;
const QUIET_INTERACTION_THRESHOLD: f64 = 0.35;
const POINTER_DEADZONE_NORM: f64 = 0.008;

const MIN_MEDIA_AVG_FPS: f64 = 18.0;
const MIN_MEDIA_BUCKET_FPS: f64 = 15.0;
const MIN_VIDEO_BUCKET_RATIO: f64 = 0.75;
const MIN_AUDIO_BUCKET_RATIO: f64 = 0.75;

const QUIET_INPUT_BEFORE_PROMOTE: Duration = Duration::from_millis(3_500);
const PROMOTE_DWELL: Duration = Duration::from_millis(4_000);
const POST_DEMOTE_COOLDOWN: Duration = Duration::from_millis(5_000);
const PLAYBACK_STOP_GRACE: Duration = Duration::from_millis(2_500);
const DEMOTE_VIDEO_FPS_THRESHOLD: f64 = 10.0;

impl Default for ModeClassifier {
    fn default() -> Self {
        Self::new(SyncModePolicy::Auto)
    }
}

impl ModeClassifier {
    pub fn new(policy: SyncModePolicy) -> Self {
        let effective = match policy {
            SyncModePolicy::Media => EffectiveSyncMode::Media,
            SyncModePolicy::Auto => EffectiveSyncMode::Office,
            SyncModePolicy::Game => EffectiveSyncMode::Game,
        };
        Self {
            policy,
            effective,
            host: None,
            relative_mouse_mode: false,
            interaction_score: 0.0,
            last_decay_at: None,
            last_pointer_norm: None,
            last_discrete_input_at: None,
            last_strong_input_at: None,
            interaction_started: None,
            bucket_start: None,
            bucket_video_frames: 0,
            bucket_audio_active_ticks: 0,
            bucket_audio_total_ticks: 0,
            history: VecDeque::with_capacity(HISTORY_BUCKETS + 1),
            promote_eligible_since: None,
            playback_stopped_since: None,
            last_demoted_at: None,
            transition_count: 0,
        }
    }

    pub fn policy(&self) -> SyncModePolicy {
        self.policy
    }

    pub fn effective_mode(&self) -> EffectiveSyncMode {
        self.effective
    }

    pub fn transition_count(&self) -> u64 {
        self.transition_count
    }

    pub fn interaction_score(&self) -> f64 {
        self.interaction_score
    }

    /// The scene the user locked by hand, if any.
    pub fn manual(&self) -> Option<Scene> {
        match self.policy {
            SyncModePolicy::Game => Some(Scene::Game),
            SyncModePolicy::Media => Some(Scene::Media),
            SyncModePolicy::Auto => None,
        }
    }

    /// Call for every new connection with what that Host negotiated.
    pub fn use_host(&mut self, detects_scenes: bool) {
        self.host = detects_scenes.then_some(Scene::Office);
        self.reset_session();
    }

    /// Ignored unless this Host negotiated scene detection.
    pub fn from_host(&mut self, scene: Scene) -> EffectiveSyncMode {
        if self.host.is_some() {
            self.host = Some(scene);
            if self.policy == SyncModePolicy::Auto {
                let next = scene.into();
                self.transition_count += u64::from(self.effective != next);
                self.effective = next;
            }
        }
        self.effective
    }

    pub fn set_policy(&mut self, policy: SyncModePolicy) -> EffectiveSyncMode {
        if self.policy == policy {
            return self.effective;
        }
        self.policy = policy;
        self.promote_eligible_since = None;
        self.playback_stopped_since = None;
        self.interaction_started = None;
        // The last report may echo the lock being released. The Host reports again.
        self.host = self.host.map(|_| Scene::Office);
        let next = match policy {
            SyncModePolicy::Game => EffectiveSyncMode::Game,
            SyncModePolicy::Media => EffectiveSyncMode::Media,
            SyncModePolicy::Auto if self.host.is_some() => EffectiveSyncMode::Office,
            SyncModePolicy::Auto if self.relative_mouse_mode => EffectiveSyncMode::Game,
            SyncModePolicy::Auto => EffectiveSyncMode::Office,
        };
        if next != self.effective {
            self.effective = next;
            self.transition_count += 1;
        }
        self.effective
    }

    pub fn reset_session(&mut self) {
        self.host = self.host.map(|_| Scene::Office);
        self.interaction_score = 0.0;
        self.last_decay_at = None;
        self.last_pointer_norm = None;
        self.last_discrete_input_at = None;
        self.last_strong_input_at = None;
        self.interaction_started = None;
        self.bucket_start = None;
        self.bucket_video_frames = 0;
        self.bucket_audio_active_ticks = 0;
        self.bucket_audio_total_ticks = 0;
        self.history.clear();
        self.promote_eligible_since = None;
        self.playback_stopped_since = None;
        self.last_demoted_at = None;
        if self.policy == SyncModePolicy::Auto {
            self.effective = EffectiveSyncMode::Office;
        }
    }

    pub fn set_relative_mouse_mode(&mut self, enabled: bool, now: Instant) -> EffectiveSyncMode {
        self.relative_mouse_mode = enabled;
        if self.policy == SyncModePolicy::Auto && self.host.is_none() {
            if enabled {
                self.last_strong_input_at = Some(now);
                self.promote_eligible_since = None;
                if self.effective != EffectiveSyncMode::Game {
                    self.effective = EffectiveSyncMode::Game;
                    self.transition_count += 1;
                }
            } else if self.effective == EffectiveSyncMode::Game {
                self.return_to_office(now);
            }
        }
        self.effective
    }

    /// Records a pointer move using normalized viewport coordinates only (no content/UI inspection).
    pub fn on_pointer_move(&mut self, norm_x: f64, norm_y: f64, dragging: bool, now: Instant) -> EffectiveSyncMode {
        self.decay_interaction(now);
        if let Some((px, py)) = self.last_pointer_norm {
            let dist = ((norm_x - px).powi(2) + (norm_y - py).powi(2)).sqrt();
            if dist > POINTER_DEADZONE_NORM {
                let scale = if dragging { 10.0 } else { 6.0 };
                let weight = (dist * scale).min(1.5);
                self.add_interaction(weight, dragging, now);
            }
        }
        self.last_pointer_norm = Some((norm_x, norm_y));
        self.effective
    }

    /// Records a mouse button press/release (no coordinates or target details retained).
    pub fn on_pointer_button(&mut self, pressed: bool, now: Instant) -> EffectiveSyncMode {
        self.decay_interaction(now);
        if pressed {
            self.add_interaction(1.2, true, now);
        } else {
            self.add_interaction(0.3, false, now);
        }
        self.effective
    }

    /// Records a mouse wheel scroll event.
    pub fn on_scroll(&mut self, now: Instant) -> EffectiveSyncMode {
        self.decay_interaction(now);
        self.add_interaction(0.7, true, now);
        self.effective
    }

    /// Records a key activity pulse ONLY (never stores keycode, character, or modifier details).
    pub fn on_key_activity(&mut self, pressed: bool, is_repeat: bool, now: Instant) -> EffectiveSyncMode {
        self.decay_interaction(now);
        if pressed {
            let weight = if is_repeat { 0.6 } else { 1.4 };
            self.add_interaction(weight, true, now);
        }
        self.effective
    }

    /// Records one decoded/presented video frame for cadence tracking.
    pub fn on_video_frame(&mut self, now: Instant) {
        self.advance_bucket_if_needed(now);
        self.bucket_video_frames = self.bucket_video_frames.saturating_add(1);
    }

    /// Periodic evaluation tick (call every ~200 ms with live audio running/muted/active-signal state).
    pub fn evaluate(
        &mut self,
        now: Instant,
        video_active: bool,
        audio_running_unmuted: bool,
        audio_has_active_signal: bool,
    ) -> EffectiveSyncMode {
        self.decay_interaction(now);
        self.advance_bucket_if_needed(now);

        self.bucket_audio_total_ticks = self.bucket_audio_total_ticks.saturating_add(1);
        if audio_running_unmuted && audio_has_active_signal {
            self.bucket_audio_active_ticks = self.bucket_audio_active_ticks.saturating_add(1);
        }

        if self.policy != SyncModePolicy::Auto {
            self.effective = match self.policy {
                SyncModePolicy::Game => EffectiveSyncMode::Game,
                SyncModePolicy::Media => EffectiveSyncMode::Media,
                SyncModePolicy::Auto => unreachable!(),
            };
            return self.effective;
        }

        if self.host.is_some() {
            return self.effective;
        }
        if self.relative_mouse_mode {
            return self.set_relative_mouse_mode(true, now);
        }
        if !video_active || !audio_running_unmuted {
            self.promote_eligible_since = None;
            self.return_to_office(now);
            return self.effective;
        }

        let (avg_fps, video_steady_ratio, audio_active_ratio, enough_history) =
            self.cadence_summary();

        match self.effective {
            EffectiveSyncMode::Game => unreachable!("game requires relative mouse in auto"),
            EffectiveSyncMode::Office => {
                self.playback_stopped_since = None;
                let cooldown_clear = self
                    .last_demoted_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= POST_DEMOTE_COOLDOWN);
                let input_quiet = self.interaction_score < QUIET_INTERACTION_THRESHOLD
                    && self
                        .last_discrete_input_at
                        .is_none_or(|t| now.saturating_duration_since(t) >= QUIET_INPUT_BEFORE_PROMOTE)
                    && self
                        .last_strong_input_at
                        .is_none_or(|t| now.saturating_duration_since(t) >= PROMOTE_DWELL);

                let continuous_av = enough_history
                    && avg_fps >= MIN_MEDIA_AVG_FPS
                    && video_steady_ratio >= MIN_VIDEO_BUCKET_RATIO
                    && audio_active_ratio >= MIN_AUDIO_BUCKET_RATIO;

                if cooldown_clear && input_quiet && continuous_av {
                    let since = *self.promote_eligible_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= PROMOTE_DWELL {
                        self.effective = EffectiveSyncMode::Media;
                        self.transition_count += 1;
                        self.promote_eligible_since = None;
                    }
                } else {
                    self.promote_eligible_since = None;
                }
            }
            EffectiveSyncMode::Media => {
                self.promote_eligible_since = None;
                // Check if playback stopped (static screen OR sustained silence)
                let playback_ended =
                    avg_fps < DEMOTE_VIDEO_FPS_THRESHOLD || audio_active_ratio < 0.25;
                if playback_ended {
                    let since = *self.playback_stopped_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= PLAYBACK_STOP_GRACE {
                        self.return_to_office(now);
                        self.playback_stopped_since = None;
                    }
                } else {
                    self.playback_stopped_since = None;
                }
            }
        }

        self.effective
    }

    fn add_interaction(&mut self, weight: f64, discrete: bool, now: Instant) {
        self.interaction_score = (self.interaction_score + weight).min(12.0);
        if discrete {
            self.last_discrete_input_at = Some(now);
        }
        if self.interaction_score >= STRONG_INTERACTION_THRESHOLD {
            // Require fresh, sustained events. Score decay alone must not turn a
            // double click or a short playback shortcut into a mode change.
            if self.last_strong_input_at.is_none_or(|last| {
                now.saturating_duration_since(last) > Duration::from_millis(500)
            }) {
                self.interaction_started = None;
            }
            self.last_strong_input_at = Some(now);
            self.promote_eligible_since = None;
            let since = *self.interaction_started.get_or_insert(now);
            if self.effective == EffectiveSyncMode::Media
                && now.saturating_duration_since(since) >= Duration::from_millis(800)
            {
                self.return_to_office(now);
            }
        }
    }

    fn decay_interaction(&mut self, now: Instant) {
        if let Some(prev) = self.last_decay_at {
            let dt = now.saturating_duration_since(prev).as_secs_f64();
            if dt > 0.0 {
                let factor = 0.5_f64.powf(dt / INTERACTION_HALF_LIFE_SECS);
                self.interaction_score *= factor;
                if self.interaction_score < 1e-4 {
                    self.interaction_score = 0.0;
                }
            }
        }
        self.last_decay_at = Some(now);
    }

    fn return_to_office(&mut self, now: Instant) {
        // Only local detection may demote. A Host reports the end of a scene itself.
        if self.policy == SyncModePolicy::Auto
            && self.host.is_none()
            && self.effective != EffectiveSyncMode::Office
        {
            self.effective = EffectiveSyncMode::Office;
            self.last_demoted_at = Some(now);
            self.transition_count += 1;
        }
    }

    fn advance_bucket_if_needed(&mut self, now: Instant) {
        let Some(start) = self.bucket_start else {
            self.bucket_start = Some(now);
            return;
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed < BUCKET_DURATION {
            return;
        }
        let secs = elapsed.as_secs_f64().max(0.05);
        let fps = self.bucket_video_frames as f64 / secs;
        let audio_active = self.bucket_audio_total_ticks > 0
            && (self.bucket_audio_active_ticks as f64 / self.bucket_audio_total_ticks as f64) >= 0.5;

        if self.history.len() >= HISTORY_BUCKETS {
            self.history.pop_front();
        }
        self.history.push_back(CadenceBucket { fps, audio_active });

        // If a huge gap occurred (> 2 buckets), fill missed idle buckets so stale fps decays cleanly.
        let extra_idle = ((elapsed.as_millis() / BUCKET_DURATION.as_millis()) as usize)
            .saturating_sub(1)
            .min(HISTORY_BUCKETS);
        for _ in 0..extra_idle {
            if self.history.len() >= HISTORY_BUCKETS {
                self.history.pop_front();
            }
            self.history.push_back(CadenceBucket {
                fps: 0.0,
                audio_active: false,
            });
        }

        self.bucket_start = Some(now);
        self.bucket_video_frames = 0;
        self.bucket_audio_active_ticks = 0;
        self.bucket_audio_total_ticks = 0;
    }

    fn cadence_summary(&self) -> (f64, f64, f64, bool) {
        if self.history.is_empty() {
            return (0.0, 0.0, 0.0, false);
        }
        let n = self.history.len() as f64;
        let avg_fps = self.history.iter().map(|b| b.fps).sum::<f64>() / n;
        let video_steady = self
            .history
            .iter()
            .filter(|b| b.fps >= MIN_MEDIA_BUCKET_FPS)
            .count() as f64
            / n;
        let audio_steady = self.history.iter().filter(|b| b.audio_active).count() as f64 / n;
        (avg_fps, video_steady, audio_steady, self.history.len() >= 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pump_playback(
        cls: &mut ModeClassifier,
        start: Instant,
        duration_ms: u64,
        fps: u64,
        audio_active: bool,
    ) {
        let step_ms = 200u64;
        let frames_per_step = (fps * step_ms) / 1000;
        let steps = duration_ms / step_ms;
        for s in 0..steps {
            let t = start + Duration::from_millis(s * step_ms);
            for f in 0..frames_per_step {
                let ft = t + Duration::from_millis((f * step_ms) / frames_per_step.max(1));
                cls.on_video_frame(ft);
            }
            cls.evaluate(t + Duration::from_millis(step_ms - 1), true, true, audio_active);
        }
    }

    #[test]
    fn promotes_to_media_only_on_multi_signal_steady_playback() {
        let mut cls = ModeClassifier::new(SyncModePolicy::Auto);
        let t0 = Instant::now();

        // 1. Music on static desktop (audio active, 0 fps) -> MUST stay Office
        pump_playback(&mut cls, t0, 10_000, 0, true);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Office);

        // 2. Silent 60fps animation (60 fps, audio silent) -> MUST stay Office
        pump_playback(&mut cls, t0 + Duration::from_secs(10), 10_000, 60, false);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Office);

        // 3. Steady 30fps video + continuous active audio + quiet input -> transitions to Media
        pump_playback(&mut cls, t0 + Duration::from_secs(20), 9_000, 30, true);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);
    }

    #[test]
    fn brief_input_preserves_media_and_sustained_work_returns_to_office() {
        let mut cls = ModeClassifier::new(SyncModePolicy::Auto);
        let t0 = Instant::now();
        pump_playback(&mut cls, t0, 9_000, 60, true);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);

        // Tiny accidental mouse bump (desk vibration) must NOT kick out of Media
        let t_bump = t0 + Duration::from_millis(9_100);
        cls.on_pointer_move(0.500, 0.500, false, t_bump);
        cls.on_pointer_move(0.503, 0.502, false, t_bump + Duration::from_millis(10));
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);

        let t_burst = t0 + Duration::from_millis(9_200);
        cls.on_key_activity(true, false, t_burst);
        cls.on_key_activity(true, false, t_burst + Duration::from_millis(30));
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);
        for i in 1..=5 {
            cls.on_scroll(t_burst + Duration::from_millis(i * 200));
        }
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Office);
        pump_playback(&mut cls, t_burst + Duration::from_millis(1_100), 3_000, 60, true);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Office);

        // After sustained quiet playback past cooldown + dwell, smoothly promotes back to Media
        pump_playback(&mut cls, t_burst + Duration::from_millis(4_100), 9_000, 60, true);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);
    }

    #[test]
    fn ordinary_interactions_and_playback_stop_fall_back_to_office() {
        let mut cls = ModeClassifier::default();
        let t = Instant::now();
        for i in 0..40 {
            let now = t + Duration::from_millis(i * 100);
            cls.on_pointer_button(i % 2 == 0, now);
            cls.on_pointer_move((i % 2) as f64, 0.5, true, now);
            cls.on_scroll(now);
            cls.on_key_activity(true, false, now);
            assert_eq!(cls.evaluate(now, true, true, false), EffectiveSyncMode::Office);
        }
        assert_eq!(cls.transition_count(), 0);
        assert_eq!(cls.set_relative_mouse_mode(true, t + Duration::from_secs(4)), EffectiveSyncMode::Game);
        assert_eq!(cls.set_relative_mouse_mode(false, t + Duration::from_secs(5)), EffectiveSyncMode::Office);
        pump_playback(&mut cls, t + Duration::from_secs(6), 15_000, 30, true);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);
        pump_playback(&mut cls, t + Duration::from_secs(21), 8_000, 0, false);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Office);
        cls.set_policy(SyncModePolicy::Game);
        cls.reset_session();
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Game);
        assert_eq!(cls.set_policy(SyncModePolicy::Auto), EffectiveSyncMode::Office);
    }

    #[test]
    fn manual_policy_overrides_classifier_completely() {
        let mut cls = ModeClassifier::new(SyncModePolicy::Media);
        let t0 = Instant::now();
        cls.on_key_activity(true, false, t0);
        cls.on_key_activity(true, false, t0 + Duration::from_millis(10));
        cls.set_relative_mouse_mode(true, t0 + Duration::from_millis(20));
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);

        cls.set_policy(SyncModePolicy::Game);
        pump_playback(&mut cls, t0 + Duration::from_millis(100), 10_000, 60, true);
        assert_eq!(cls.effective_mode(), EffectiveSyncMode::Game);
    }
}

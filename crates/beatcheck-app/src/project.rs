//! BeatCheck Project (`.beatcheck`) persistence: save and reload edited markers,
//! beat grid settings, In/Out points, original algorithm snapshot, and timeline
//! export settings for any song so you can come back, tweak edits, and re-export EDLs.

use beatcheck_core::model::{TrackAnalysis, WaveformBin};
use beatcheck_edl::ExportSettings;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

pub const PROJECT_EXTENSION: &str = "beatcheck";
pub const PROJECT_FORMAT_VERSION: u32 = 1;

/// Maximum preview waveform bins saved inside `.beatcheck` files.
/// Keeps project files compact (~100 KB instead of ~30 MB) and fast to save while still
/// displaying the song's waveform even if the audio file is temporarily missing.
/// When audio is resolved on load, BeatCheck recomputes full 400 bins/sec resolution.
const MAX_SAVED_WAVEFORM_BINS: usize = 1600;

/// Full persistent project snapshot stored in a `.beatcheck` JSON file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BeatCheckProject {
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    /// Original absolute path to the source audio track.
    pub audio_file_path: String,
    /// Path to the audio track relative to the `.beatcheck` file's directory (portable across moved folders).
    #[serde(default)]
    pub audio_relative_path: Option<String>,
    /// Current edited track analysis (markers, BPM, time sig, grid mode, phase, In/Out, preview waveform, raw detections).
    pub track: TrackAnalysis,
    /// Pristine initial algorithm output (stored without duplicate waveform bins) so "Reset" works after reopening.
    #[serde(default)]
    pub original_track: Option<TrackAnalysis>,
    /// Export settings (FPS, Start Timecode, Cut Anticipation, In/Out range/rebase, colors, filters, templates).
    pub export: ExportSettings,
}

fn default_format_version() -> u32 {
    PROJECT_FORMAT_VERSION
}

impl BeatCheckProject {
    pub fn new(
        project_path: &Path,
        track: &TrackAnalysis,
        original_track: Option<&TrackAnalysis>,
        export: &ExportSettings,
    ) -> Self {
        let audio_path = Path::new(&track.file_path);
        let audio_relative_path = project_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .and_then(|proj_dir| compute_relative_path(proj_dir, audio_path))
            .map(|rel| rel.to_string_lossy().replace('\\', "/"));

        // Downsample track waveform to a lightweight preview so `.beatcheck` files stay ~100 KB
        // and save instantaneously on the UI thread (full 400 bins/sec waveform is recomputed on load).
        let mut compact_track = track.clone();
        let (preview_bins, preview_bps) = downsample_waveform(
            &track.waveform,
            track.waveform_bins_per_sec,
            MAX_SAVED_WAVEFORM_BINS,
        );
        compact_track.waveform = preview_bins;
        compact_track.waveform_bins_per_sec = preview_bps;

        // Strip duplicate waveform bins from `original_track` (restored from active track on load).
        let compact_original = original_track.map(|orig| {
            let mut o = orig.clone();
            o.waveform.clear();
            o
        });

        Self {
            format_version: PROJECT_FORMAT_VERSION,
            audio_file_path: track.file_path.clone(),
            audio_relative_path,
            track: compact_track,
            original_track: compact_original,
            export: export.clone(),
        }
    }

    /// Save atomically to `path` (ensuring `.beatcheck` extension).
    pub fn save_to_path(&self, path: &Path) -> Result<PathBuf, String> {
        let target = ensure_project_extension(path);
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let json = serde_json::to_string(self)
            .map_err(|e| format!("Failed to serialize project: {e}"))?;

        let tmp_path = target.with_extension("beatcheck.tmp");
        if std::fs::write(&tmp_path, &json).is_ok() {
            if std::fs::rename(&tmp_path, &target).is_ok() {
                return Ok(target);
            }
            let _ = std::fs::remove_file(&tmp_path);
        }
        std::fs::write(&target, json)
            .map_err(|e| format!("Failed to write {}: {e}", target.display()))?;
        Ok(target)
    }

    /// Load a `.beatcheck` project file from disk and sanitize invariants.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
        let mut proj: Self = serde_json::from_str(&text)
            .map_err(|e| format!("Invalid BeatCheck project file: {e}"))?;
        if proj.format_version > PROJECT_FORMAT_VERSION {
            return Err(format!(
                "Project format v{} is newer than this version of BeatCheck (supports up to v{})",
                proj.format_version, PROJECT_FORMAT_VERSION
            ));
        }

        if proj.track.file_path.is_empty() && !proj.audio_file_path.is_empty() {
            proj.track.file_path = proj.audio_file_path.clone();
        }
        sanitize_track_invariants(&mut proj.track);

        if let Some(orig) = proj.original_track.as_mut() {
            if orig.file_path.is_empty() {
                orig.file_path = proj.track.file_path.clone();
            }
            if orig.waveform.is_empty() && !proj.track.waveform.is_empty() {
                orig.waveform = proj.track.waveform.clone();
                orig.waveform_bins_per_sec = proj.track.waveform_bins_per_sec;
            }
            sanitize_track_invariants(orig);
        }

        Ok(proj)
    }

    /// Resolve the audio file for this project (cross-platform across Windows & macOS/Linux):
    /// 1. Relative path from the `.beatcheck` directory (works when project + song moved together)
    /// 2. Saved absolute path (`audio_file_path` / `track.file_path`)
    /// 3. Same audio filename placed right beside the `.beatcheck` file
    pub fn resolve_audio_path(&self, project_path: &Path) -> Option<PathBuf> {
        if let Some(proj_dir) = project_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Some(rel) = &self.audio_relative_path {
                if let Some(candidate) = join_cross_platform_relative(proj_dir, rel) {
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }

        for raw in [&self.audio_file_path, &self.track.file_path] {
            if !raw.trim().is_empty() {
                let candidate = PathBuf::from(raw);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }

        if let Some(proj_dir) = project_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let source = if !self.audio_file_path.is_empty() {
                &self.audio_file_path
            } else {
                &self.track.file_path
            };
            if let Some(fname) = extract_cross_platform_basename(source) {
                let sibling = proj_dir.join(fname);
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
        }

        None
    }
}

/// Sanitizes numeric and ID invariants on loaded `TrackAnalysis` so manually edited or
/// older project files can never divide by zero or create duplicate marker IDs.
fn sanitize_track_invariants(track: &mut TrackAnalysis) {
    if !track.duration_sec.is_finite() || track.duration_sec <= 0.0 {
        track.duration_sec = track
            .marks
            .iter()
            .map(|m| m.time_sec)
            .filter(|t| t.is_finite() && *t >= 0.0)
            .fold(1.0f64, f64::max);
    }
    if !track.detected_bpm.is_finite() || track.detected_bpm <= 0.0 {
        track.detected_bpm = 120.0;
    }
    if !track.active_bpm.is_finite() || track.active_bpm <= 0.0 {
        track.active_bpm = track.detected_bpm;
    }
    if !track.bpm_multiplier.is_finite() || track.bpm_multiplier <= 0.0 {
        track.bpm_multiplier = 1.0;
    }
    if !track.waveform_bins_per_sec.is_finite() || track.waveform_bins_per_sec <= 0.0 {
        track.waveform_bins_per_sec = if !track.waveform.is_empty() {
            (track.waveform.len() as f64 / track.duration_sec).max(1.0) as f32
        } else {
            100.0
        };
    }
    if !track.in_point_sec.is_finite() {
        track.in_point_sec = 0.0;
    }
    if !track.out_point_sec.is_finite() || track.out_point_sec <= 0.0 {
        track.out_point_sec = track.duration_sec;
    }
    track.in_point_sec = track.in_point_sec.clamp(0.0, track.duration_sec);
    track.out_point_sec = track
        .out_point_sec
        .clamp(track.in_point_sec, track.duration_sec);
    if track.sample_rate == 0 {
        track.sample_rate = 44_100;
    }
    if track.channels == 0 {
        track.channels = 2;
    }
    let max_id = track.marks.iter().map(|m| m.id).max().unwrap_or(0);
    track.next_mark_id = track.next_mark_id.max(max_id.saturating_add(1)).max(1);
}

/// Downsamples waveform bins to at most `max_bins` while preserving peak envelope and scaling `bins_per_sec`.
fn downsample_waveform(
    bins: &[WaveformBin],
    bins_per_sec: f32,
    max_bins: usize,
) -> (Vec<WaveformBin>, f32) {
    if bins.len() <= max_bins || max_bins == 0 {
        return (bins.to_vec(), bins_per_sec);
    }
    let stride = bins.len().div_ceil(max_bins);
    let mut out = Vec::with_capacity(bins.len().div_ceil(stride));
    for chunk in bins.chunks(stride) {
        let mut peak = 0.0f32;
        let mut rms_sum = 0.0f32;
        let mut low = 0.0f32;
        let mut mid = 0.0f32;
        let mut high = 0.0f32;
        for b in chunk {
            peak = peak.max(b.peak);
            rms_sum += b.rms;
            low = low.max(b.low);
            mid = mid.max(b.mid);
            high = high.max(b.high);
        }
        out.push(WaveformBin {
            peak,
            rms: rms_sum / chunk.len() as f32,
            low,
            mid,
            high,
        });
    }
    let scaled_bps = (bins_per_sec / stride as f32).max(0.5);
    (out, scaled_bps)
}

/// Extracts the filename component from either a Windows (`\`) or POSIX (`/`) path string.
fn extract_cross_platform_basename(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.rsplit(['/', '\\']).find(|seg| !seg.is_empty())
}

/// Joins a saved cross-platform relative path (which may contain `/` or `\`) onto `base_dir`,
/// rejecting absolute paths or Windows drive prefixes.
fn join_cross_platform_relative(base_dir: &Path, rel: &str) -> Option<PathBuf> {
    let trimmed = rel.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':')
    {
        return None;
    }
    let mut out = base_dir.to_path_buf();
    let mut pushed_any = false;
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        out.push(seg);
        pushed_any = true;
    }
    pushed_any.then_some(out)
}

/// Returns true if `path` has the `.beatcheck` project extension (case-insensitive).
pub fn is_project_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(PROJECT_EXTENSION))
}

/// Ensures `path` ends with `.beatcheck` if it does not already.
pub fn ensure_project_extension(path: &Path) -> PathBuf {
    if is_project_path(path) {
        path.to_path_buf()
    } else {
        let mut os = path.as_os_str().to_os_string();
        os.push(".");
        os.push(PROJECT_EXTENSION);
        PathBuf::from(os)
    }
}

/// Computes a clean relative path from directory `base` to file `target`, if both share a root.
fn compute_relative_path(base: &Path, target: &Path) -> Option<PathBuf> {
    let base_norm = normalize_components(base);
    let target_norm = normalize_components(target);
    if base_norm.is_empty() || target_norm.is_empty() {
        return None;
    }

    // Require matching prefix/root structure so absolute vs relative or cross-drive paths stay absolute
    let base_has_root = base_norm.iter().any(|c| matches!(c, Component::RootDir));
    let target_has_root = target_norm.iter().any(|c| matches!(c, Component::RootDir));
    if base_has_root != target_has_root {
        return None;
    }
    if !components_equal(&base_norm[0], &target_norm[0]) {
        return None;
    }

    let mut common = 0usize;
    while common < base_norm.len()
        && common < target_norm.len()
        && components_equal(&base_norm[common], &target_norm[common])
    {
        common += 1;
    }

    let mut out = PathBuf::new();
    for _ in common..base_norm.len() {
        out.push("..");
    }
    for comp in &target_norm[common..] {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn components_equal(a: &Component<'_>, b: &Component<'_>) -> bool {
    match (a, b) {
        (Component::Prefix(pa), Component::Prefix(pb)) => pa
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy()),
        _ => a == b,
    }
}

fn normalize_components(path: &Path) -> Vec<Component<'_>> {
    let mut out: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.last(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push(comp);
                }
            }
            _ => out.push(comp),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use beatcheck_core::model::{BeatMark, GridMode, MarkKind, TimeSignature, WaveformBin};
    use beatcheck_edl::FrameRate;

    fn sample_track(audio_path: &str) -> TrackAnalysis {
        TrackAnalysis {
            title: "Night Drive".to_string(),
            file_path: audio_path.to_string(),
            sample_rate: 44100,
            channels: 2,
            duration_sec: 182.5,
            detected_bpm: 124.0,
            active_bpm: 124.0,
            bpm_multiplier: 1.0,
            tempo_stability: 0.99,
            detected_time_sig: TimeSignature::FourFour,
            active_time_sig: TimeSignature::FourFour,
            grid_mode: GridMode::LockedConstantBpm,
            detection_engine: "Beat This! Neural".to_string(),
            downbeat_phase_shift: 1,
            extrapolate_silence: true,
            in_point_sec: 4.0,
            out_point_sec: 160.0,
            marks: vec![
                BeatMark {
                    id: 10,
                    time_sec: 4.0,
                    kind: MarkKind::Downbeat,
                    bar: 1,
                    beat_in_bar: 1,
                    energy: 0.95,
                    confidence: 0.98,
                    custom_label: Some("Intro Hit".to_string()),
                },
                BeatMark {
                    id: 11,
                    time_sec: 4.4838,
                    kind: MarkKind::RegularBeat,
                    bar: 1,
                    beat_in_bar: 2,
                    energy: 0.6,
                    confidence: 0.9,
                    custom_label: None,
                },
            ],
            raw_beat_times: vec![4.0, 4.4838],
            raw_downbeat_times: vec![4.0],
            raw_drops: vec![(32.0, 0.92)],
            drop_sensitivity: 0.65,
            waveform_bins_per_sec: 400.0,
            waveform: vec![
                WaveformBin {
                    peak: 0.8,
                    rms: 0.4,
                    low: 0.7,
                    mid: 0.3,
                    high: 0.2,
                };
                8000
            ],
            next_mark_id: 12,
        }
    }

    #[test]
    fn project_roundtrip_dedups_waveform_and_preserves_marks_and_settings() {
        let dir = std::env::temp_dir().join(format!(
            "beatcheck_proj_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let audio_file = dir.join("song.mp3");
        std::fs::write(&audio_file, b"dummy").unwrap();

        let proj_path = dir.join("Night Drive.beatcheck");
        let track = sample_track(&audio_file.display().to_string());
        let mut orig = track.clone();
        orig.marks.pop();

        let export = ExportSettings {
            frame_rate: FrameRate::Fps23_976,
            start_timecode: "01:00:00:00".to_string(),
            anticipation_frames: -1,
            rebase_in_point_to_start: true,
            ..Default::default()
        };

        let project = BeatCheckProject::new(&proj_path, &track, Some(&orig), &export);
        // Saved project downsamples track waveform and strips original_track waveform
        assert!(project.track.waveform.len() <= MAX_SAVED_WAVEFORM_BINS);
        assert!(project.original_track.as_ref().unwrap().waveform.is_empty());

        let saved_path = project.save_to_path(&proj_path).expect("save project");
        assert_eq!(saved_path, proj_path);

        let loaded = BeatCheckProject::load_from_path(&saved_path).expect("load project");
        assert_eq!(loaded.format_version, PROJECT_FORMAT_VERSION);
        assert_eq!(loaded.track.marks, track.marks);
        assert_eq!(loaded.track.in_point_sec, 4.0);
        assert_eq!(loaded.track.out_point_sec, 160.0);
        assert_eq!(loaded.export, export);
        assert_eq!(loaded.original_track.as_ref().unwrap().marks.len(), 1);
        // On load, original_track inherits preview waveform from track
        assert_eq!(
            loaded.original_track.as_ref().unwrap().waveform.len(),
            loaded.track.waveform.len()
        );
        assert_eq!(loaded.audio_relative_path.as_deref(), Some("song.mp3"));
        assert_eq!(loaded.resolve_audio_path(&saved_path), Some(audio_file.clone()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_sibling_audio_for_both_unix_and_windows_paths() {
        let dir = std::env::temp_dir().join(format!(
            "beatcheck_proj_moved_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let moved_audio = dir.join("track_final.mp3");
        std::fs::write(&moved_audio, b"dummy").unwrap();
        let proj_path = dir.join("track_final.beatcheck");

        // Unix absolute path
        let track_unix = sample_track("/Users/editor/OldFolder/track_final.mp3");
        let project_unix = BeatCheckProject {
            format_version: PROJECT_FORMAT_VERSION,
            audio_file_path: track_unix.file_path.clone(),
            audio_relative_path: Some("nonexistent/track_final.mp3".to_string()),
            track: track_unix,
            original_track: None,
            export: ExportSettings::default(),
        };
        assert_eq!(
            project_unix.resolve_audio_path(&proj_path),
            Some(moved_audio.clone())
        );

        // Windows backslash path (also tests cross-platform basename extraction)
        let track_win = sample_track(r"C:\Users\Editor\OldFolder\track_final.mp3");
        let project_win = BeatCheckProject {
            format_version: PROJECT_FORMAT_VERSION,
            audio_file_path: track_win.file_path.clone(),
            audio_relative_path: None,
            track: track_win,
            original_track: None,
            export: ExportSettings::default(),
        };
        assert_eq!(
            extract_cross_platform_basename(r"C:\Users\Editor\OldFolder\track_final.mp3"),
            Some("track_final.mp3")
        );
        assert_eq!(project_win.resolve_audio_path(&proj_path), Some(moved_audio));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computes_parent_relative_path_and_rejects_future_format_version() {
        let dir = std::env::temp_dir().join(format!(
            "beatcheck_proj_rel_{}",
            std::process::id()
        ));
        let proj_sub = dir.join("projects");
        let audio_sub = dir.join("audio");
        let _ = std::fs::create_dir_all(&proj_sub);
        let _ = std::fs::create_dir_all(&audio_sub);
        let audio_file = audio_sub.join("mix.mp3");
        std::fs::write(&audio_file, b"dummy").unwrap();
        let proj_path = proj_sub.join("mix.beatcheck");

        let rel = compute_relative_path(&proj_sub, &audio_file).expect("relative path");
        assert_eq!(
            rel.to_string_lossy().replace('\\', "/"),
            "../audio/mix.mp3"
        );

        // Newer format_version must be rejected cleanly
        let mut future_proj = BeatCheckProject::new(
            &proj_path,
            &sample_track(&audio_file.display().to_string()),
            None,
            &ExportSettings::default(),
        );
        future_proj.format_version = PROJECT_FORMAT_VERSION + 1;
        future_proj.save_to_path(&proj_path).unwrap();
        let err = BeatCheckProject::load_from_path(&proj_path).unwrap_err();
        assert!(err.contains("newer than this version"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_corrupt_numeric_invariants_on_load() {
        let mut track = sample_track("song.mp3");
        track.duration_sec = 0.0;
        track.active_bpm = -10.0;
        track.detected_bpm = 0.0;
        track.waveform_bins_per_sec = 0.0;
        track.next_mark_id = 1; // lower than existing mark id 11
        track.in_point_sec = 999.0;
        track.out_point_sec = -5.0;
        sanitize_track_invariants(&mut track);
        assert!(track.duration_sec > 0.0);
        assert!(track.active_bpm > 0.0);
        assert!(track.waveform_bins_per_sec > 0.0);
        assert!(track.next_mark_id >= 12);
        assert!(track.in_point_sec <= track.out_point_sec);
    }

    #[test]
    fn ensures_beatcheck_extension_and_detects_project_paths() {
        assert!(is_project_path(Path::new("MySong.beatcheck")));
        assert!(is_project_path(Path::new("MySong.BEATCHECK")));
        assert!(!is_project_path(Path::new("MySong.mp3")));
        assert_eq!(
            ensure_project_extension(Path::new("MySong")),
            PathBuf::from("MySong.beatcheck")
        );
        assert_eq!(
            ensure_project_extension(Path::new("MySong.v2")),
            PathBuf::from("MySong.v2.beatcheck")
        );
        assert_eq!(
            ensure_project_extension(Path::new("MySong.beatcheck")),
            PathBuf::from("MySong.beatcheck")
        );
    }
}

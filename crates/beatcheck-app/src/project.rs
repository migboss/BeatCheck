//! BeatCheck Project (`.beatcheck`) persistence: save and reload edited markers,
//! beat grid settings, In/Out points, original algorithm snapshot, and timeline
//! export settings for any song so you can come back, tweak edits, and re-export EDLs.

use beatcheck_core::model::TrackAnalysis;
use beatcheck_edl::ExportSettings;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

pub const PROJECT_EXTENSION: &str = "beatcheck";
pub const PROJECT_FORMAT_VERSION: u32 = 1;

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
    /// Current edited track analysis (markers, BPM, time sig, grid mode, phase, In/Out, waveform, raw detections).
    pub track: TrackAnalysis,
    /// Pristine initial algorithm output so "Reset" continues working after reopening a project.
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
            .and_then(|proj_dir| compute_relative_path(proj_dir, audio_path))
            .map(|rel| rel.to_string_lossy().replace('\\', "/"));

        Self {
            format_version: PROJECT_FORMAT_VERSION,
            audio_file_path: track.file_path.clone(),
            audio_relative_path,
            track: track.clone(),
            original_track: original_track.cloned(),
            export: export.clone(),
        }
    }

    /// Save atomically to `path` (ensuring `.beatcheck` extension).
    pub fn save_to_path(&self, path: &Path) -> Result<PathBuf, String> {
        let target = ensure_project_extension(path);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(self)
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

    /// Load a `.beatcheck` project file from disk.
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
        // Keep track.file_path populated if only audio_file_path was present
        if proj.track.file_path.is_empty() && !proj.audio_file_path.is_empty() {
            proj.track.file_path = proj.audio_file_path.clone();
        }
        Ok(proj)
    }

    /// Resolve the audio file for this project:
    /// 1. Relative path from the `.beatcheck` directory (works when project + song moved together)
    /// 2. Saved absolute path (`audio_file_path` / `track.file_path`)
    /// 3. Same audio filename placed right beside the `.beatcheck` file
    pub fn resolve_audio_path(&self, project_path: &Path) -> Option<PathBuf> {
        if let Some(proj_dir) = project_path.parent() {
            if let Some(rel) = &self.audio_relative_path {
                if !rel.trim().is_empty() {
                    let candidate = proj_dir.join(rel);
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

        if let Some(proj_dir) = project_path.parent() {
            let source = if !self.audio_file_path.is_empty() {
                &self.audio_file_path
            } else {
                &self.track.file_path
            };
            if let Some(fname) = Path::new(source).file_name() {
                let sibling = proj_dir.join(fname);
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
        }

        None
    }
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

    // Require matching prefix/root on Windows/Unix so cross-drive paths stay absolute
    if base_norm[0] != target_norm[0] {
        return None;
    }

    let mut common = 0usize;
    while common < base_norm.len()
        && common < target_norm.len()
        && base_norm[common] == target_norm[common]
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
            waveform_bins_per_sec: 100.0,
            waveform: vec![WaveformBin {
                peak: 0.8,
                rms: 0.4,
                low: 0.7,
                mid: 0.3,
                high: 0.2,
            }],
            next_mark_id: 12,
        }
    }

    #[test]
    fn project_roundtrip_preserves_marks_original_and_export_settings() {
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

        let mut export = ExportSettings::default();
        export.frame_rate = FrameRate::Fps23_976;
        export.start_timecode = "01:00:00:00".to_string();
        export.anticipation_frames = -1;
        export.rebase_in_point_to_start = true;

        let project = BeatCheckProject::new(&proj_path, &track, Some(&orig), &export);
        let saved_path = project.save_to_path(&proj_path).expect("save project");
        assert_eq!(saved_path, proj_path);

        let loaded = BeatCheckProject::load_from_path(&saved_path).expect("load project");
        assert_eq!(loaded.format_version, PROJECT_FORMAT_VERSION);
        assert_eq!(loaded.track.marks, track.marks);
        assert_eq!(loaded.track.in_point_sec, 4.0);
        assert_eq!(loaded.track.out_point_sec, 160.0);
        assert_eq!(loaded.export, export);
        assert_eq!(loaded.original_track.as_ref().unwrap().marks.len(), 1);
        assert_eq!(loaded.audio_relative_path.as_deref(), Some("song.mp3"));
        assert_eq!(loaded.resolve_audio_path(&saved_path), Some(audio_file.clone()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_sibling_audio_when_project_folder_moved() {
        let dir = std::env::temp_dir().join(format!(
            "beatcheck_proj_moved_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let moved_audio = dir.join("track_final.mp3");
        std::fs::write(&moved_audio, b"dummy").unwrap();
        let proj_path = dir.join("track_final.beatcheck");

        // Simulate a project originally saved on another machine / folder
        let track = sample_track("/Users/editor/OldFolder/track_final.mp3");
        let project = BeatCheckProject {
            format_version: PROJECT_FORMAT_VERSION,
            audio_file_path: track.file_path.clone(),
            audio_relative_path: Some("nonexistent/track_final.mp3".to_string()),
            track,
            original_track: None,
            export: ExportSettings::default(),
        };

        assert_eq!(project.resolve_audio_path(&proj_path), Some(moved_audio));
        let _ = std::fs::remove_dir_all(&dir);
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

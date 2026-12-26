//! What a video file contains — its picture stream, sound and subtitle
//! tracks, length and size — read once per file with ffprobe, off the main
//! thread. Playback needs it before anything decodes (the frame rate times
//! every frame, and the default tracks pick what plays), and the context
//! menu lists its tracks and file details. An image's details, which only the
//! menu wants, come from its header.
//!
//! For a streamed video, the probe first asks the server where it plays from,
//! then probes that
//! through the [`StreamRelay`], and carries the answer, so playback reads
//! the stream through the relay too.

use std::{
    collections::HashMap,
    io::BufReader,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use anyhow::{bail, Context, Result};
use bevy::prelude::*;
use image::{ImageFormat, ImageReader};
use serde::Deserialize;

use spatial_api::SpatialApiClient;

use crate::background_work::{drop_in_background_if_ready, spawn_background, CompletedWork};
use crate::broken_files::image_format_name;
use crate::media_decode::{open_regular_image_file, MediaLocation, VideoStart};
use crate::stream_relay::StreamRelay;

/// Subtitle codecs libass can draw from their text. Image-based subtitles
/// (Blu-ray PGS, DVD, DVB) need a different renderer.
const TEXT_SUBTITLE_CODECS: [&str; 7] =
    ["ass", "ssa", "subrip", "srt", "webvtt", "mov_text", "text"];

#[derive(Clone, Debug, PartialEq)]
pub struct MediaInfo {
    pub video: Option<VideoStreamInfo>,
    pub audio_tracks: Vec<MediaTrack>,
    pub subtitle_tracks: Vec<MediaTrack>,
    pub duration_seconds: Option<f32>,
    pub size_bytes: Option<u64>,
    /// The file's first timestamp. Seeks count from it, while subtitle
    /// events are timed on the file's own clock, which starts here.
    pub start_seconds: f32,
    /// Where a streamed video plays from; `None` for a file that plays
    /// itself.
    pub playback: Option<PlaybackLocations>,
}

/// Where a streamed video's picture and sound are read from: one address,
/// or two when the site serves them apart. The sound tracks in
/// [`MediaInfo`] are the `audio` location's.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackLocations {
    pub video: MediaLocation,
    pub audio: MediaLocation,
}

impl MediaInfo {
    /// Where the picture of the file at `path` is read from.
    pub fn video_location(&self, path: &Path) -> MediaLocation {
        self.playback.as_ref().map_or_else(
            || MediaLocation::File(path.to_owned()),
            |playback| playback.video.clone(),
        )
    }

    /// Where the sound of the file at `path` is read from.
    pub fn audio_location(&self, path: &Path) -> MediaLocation {
        self.playback.as_ref().map_or_else(
            || MediaLocation::File(path.to_owned()),
            |playback| playback.audio.clone(),
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoStreamInfo {
    /// Index of the stream in the file, as ffmpeg's `-map 0:<index>` takes.
    pub stream_index: usize,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    /// Average rate, falling back to the nominal one; `None` when the file
    /// reports neither.
    pub frame_rate: Option<f32>,
    /// Only streams with a supported opaque format and matrix travel as planes.
    pub native: Option<crate::video_frame::Native>,
    pub chroma: crate::video_frame::Chroma,
}

/// One sound or subtitle track.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaTrack {
    /// Index of the stream in the file, as ffmpeg's `-map 0:<index>` takes.
    pub stream_index: usize,
    /// Position among the file's tracks of the same kind, as the subtitles
    /// filter's `si` option takes.
    pub kind_index: usize,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    /// The file flags it to play when nobody chose otherwise.
    pub default: bool,
}

impl MediaTrack {
    /// Whether libass can draw it (see `TEXT_SUBTITLE_CODECS`).
    pub fn is_text_subtitle(&self) -> bool {
        TEXT_SUBTITLE_CODECS.contains(&self.codec.as_str())
    }

    /// "Japanese", "English (Dialogue@MTBB)", or "Track 2" when the file
    /// names neither.
    pub fn label(&self) -> String {
        let language = self.language.as_deref().map(language_name);
        match (language, self.title.as_deref()) {
            (Some(language), Some(title)) => format!("{language} ({title})"),
            (Some(language), None) => language,
            (None, Some(title)) => title.to_owned(),
            (None, None) => format!("Track {}", self.kind_index + 1),
        }
    }
}

impl MediaInfo {
    /// The sound track that plays when nobody chose one: the file's default,
    /// else its first.
    pub fn default_audio_track(&self) -> Option<&MediaTrack> {
        self.audio_tracks
            .iter()
            .find(|track| track.default)
            .or_else(|| self.audio_tracks.first())
    }

    /// The subtitles shown when nobody chose any: the file's default track,
    /// if it can be drawn. A file flagging none shows none.
    pub fn default_subtitle_track(&self) -> Option<&MediaTrack> {
        self.subtitle_tracks
            .iter()
            .find(|track| track.default && track.is_text_subtitle())
    }

    pub fn audio_track(&self, stream_index: usize) -> Option<&MediaTrack> {
        self.audio_tracks
            .iter()
            .find(|track| track.stream_index == stream_index)
    }

    pub fn subtitle_track(&self, stream_index: usize) -> Option<&MediaTrack> {
        self.subtitle_tracks
            .iter()
            .find(|track| track.stream_index == stream_index)
    }
}

/// Where a file's probe stands.
#[derive(Clone, Debug)]
pub enum MediaProbe {
    Pending,
    Ready(Arc<MediaInfo>),
    /// ffprobe could not read the file; playback falls back to defaults.
    Failed,
}

impl MediaProbe {
    pub fn info(&self) -> Option<&MediaInfo> {
        match self {
            Self::Ready(info) => Some(info),
            Self::Pending | Self::Failed => None,
        }
    }
}

/// Probes by file, each run once per session: a file's streams do not
/// change while the viewer runs. One that failed runs again when the file is
/// next asked about, as the disk may be back.
#[derive(Resource, Default)]
pub struct MediaProbes {
    probes: HashMap<Arc<str>, MediaProbe>,
    completed: CompletedWork<ProbeResult>,
    /// What the catalog says each path is: the item's key and media
    /// revision, and whether it streams. A probe is valid for one revision.
    media: HashMap<Arc<str>, ProbedMedia>,
    /// The server that says where streamed videos play from.
    client: Option<SpatialApiClient>,
    /// Started with the first streamed video.
    relay: Option<StreamRelay>,
    /// The scene's folder generation `media` was read from.
    pub(crate) scene_generation: Option<u64>,
    /// The image last asked about, by path.
    image: Option<(Arc<str>, MediaProbe)>,
    completed_images: CompletedWork<(Arc<str>, Result<MediaInfo, String>)>,
}

struct ProbeResult {
    key: Arc<str>,
    path: PathBuf,
    media: Option<ProbedMedia>,
    result: Result<MediaInfo, String>,
}

/// What the catalog says about a path's media.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbedMedia {
    pub path: PathBuf,
    /// The item the path belongs to, which the server names streams by.
    pub point_key: Option<String>,
    pub session_id: Option<Arc<str>>,
    /// The media revision the probe is valid for.
    pub primary_rev: u64,
    /// The video is not on disk: it plays from where the server says.
    pub streamed: bool,
}

impl MediaProbes {
    #[cfg(test)]
    pub(crate) fn media(&self) -> &HashMap<Arc<str>, ProbedMedia> {
        &self.media
    }

    /// Keeps probes tied to the primary file and revision they read.
    pub fn set_media(&mut self, client: SpatialApiClient, media: HashMap<Arc<str>, ProbedMedia>) {
        self.probes
            .retain(|key, _| self.media.get(key) == media.get(key));
        if media.values().any(|media| media.streamed) && self.relay.is_none() {
            match StreamRelay::start() {
                Ok(relay) => self.relay = Some(relay),
                Err(error) => eprintln!("Could not start the stream relay: {error}"),
            }
        }
        drop_in_background_if_ready(std::mem::replace(&mut self.media, media));
        self.client = Some(client);
    }

    pub fn request(&mut self, key: &Arc<str>, path: &Path) {
        if matches!(
            self.probes.get(key),
            Some(MediaProbe::Pending | MediaProbe::Ready(_))
        ) {
            return;
        }
        let media = self.media.get(key).cloned();
        if media.as_ref().is_some_and(|media| media.path != path)
            || (path.as_os_str().is_empty() && !media.as_ref().is_some_and(|media| media.streamed))
        {
            return;
        }
        self.probes.insert(key.clone(), MediaProbe::Pending);
        let completed = self.completed.clone();
        let key = key.clone();
        let path = path.to_owned();
        let server = self.client.clone().zip(self.relay.clone());
        spawn_background(move || {
            let result = match media.as_ref().filter(|media| media.streamed) {
                Some(media) => match server {
                    Some((client, relay)) => probe_stream(&client, &relay, &path, media),
                    None => Err(anyhow::anyhow!("stream relay unavailable")),
                },
                None => probe_media(&MediaLocation::File(path.clone())),
            }
            .map_err(|error| format!("{error:#}"));
            completed.push(ProbeResult {
                key,
                path,
                media,
                result,
            });
        });
    }

    /// Reads the details of the image file at `path`, afresh each time: it may
    /// have been edited since. What was known stands until they arrive.
    pub fn request_image(&mut self, path: &Arc<str>) {
        if self.image(path).is_none() {
            self.image = Some((path.clone(), MediaProbe::Pending));
        }
        let completed = self.completed_images.clone();
        let path = path.clone();
        spawn_background(move || {
            let info = probe_image(Path::new(&*path)).map_err(|error| format!("{error:#}"));
            completed.push((path, info));
        });
    }

    /// The details of the image file at `path`, if it was the last asked about.
    pub fn image(&self, path: &str) -> Option<&MediaProbe> {
        self.image
            .as_ref()
            .filter(|(probed, _)| **probed == *path)
            .map(|(_, probe)| probe)
    }

    pub fn get(&self, key: &str) -> Option<&MediaProbe> {
        self.probes.get(key)
    }

    pub fn info(&self, key: &str) -> Option<&MediaInfo> {
        self.get(key).and_then(MediaProbe::info)
    }

    pub fn receive(&mut self) {
        for completion in self.completed.drain() {
            if self.media.get(&completion.key) != completion.media.as_ref()
                || !matches!(self.probes.get(&completion.key), Some(MediaProbe::Pending))
            {
                continue;
            }
            let probe = match completion.result {
                Ok(info) => MediaProbe::Ready(Arc::new(info)),
                Err(error) => {
                    eprintln!("Failed to probe {}: {error}", completion.path.display());
                    MediaProbe::Failed
                }
            };
            self.probes.insert(completion.key, probe);
        }
        for (path, info) in self.completed_images.drain() {
            if self.image(&path).is_some() {
                let probe =
                    info.map_or(MediaProbe::Failed, |info| MediaProbe::Ready(Arc::new(info)));
                self.image = Some((path, probe));
            }
        }
    }
}

pub fn receive_media_probes(
    mut probes: ResMut<MediaProbes>,
    notices: Option<ResMut<spatial_viewer_ui::ViewerNotices>>,
    mut warned: Local<bool>,
) {
    probes.receive();
    if !*warned && crate::video_frame::outdated_ffmpeg() {
        if let Some(mut notices) = notices {
            notices.post(crate::video_frame::VERSION_NOTICE);
            *warned = true;
        }
    }
}

/// Asks the server where the streamed video at `path` plays from, and
/// probes it there through `relay`. Sound served apart from the picture is
/// probed apart, and its tracks are the ones listed.
fn probe_stream(
    client: &SpatialApiClient,
    relay: &StreamRelay,
    path: &Path,
    media: &ProbedMedia,
) -> Result<MediaInfo> {
    let stream = client
        .session_media_stream(
            &path.to_string_lossy(),
            media.point_key.as_deref(),
            media.session_id.as_deref(),
        )
        .map_err(|error| {
            anyhow::anyhow!("the server could not say where it streams from: {error}")
        })?;
    let video = MediaLocation::of_input(&relay.relayed(&stream.video));
    let mut info = probe_media(&video)?;
    let audio = match &stream.audio {
        Some(audio) => {
            let audio = MediaLocation::of_input(&relay.relayed(audio));
            info.audio_tracks = probe_media(&audio)?.audio_tracks;
            audio
        }
        None => video.clone(),
    };
    info.playback = Some(PlaybackLocations { video, audio });
    Ok(info)
}

/// A local target must release the file picker even if ffprobe hangs.
pub(crate) fn probe_video_target(path: &Path) -> Result<(MediaInfo, f32, VideoStart)> {
    probe_video_file(
        path,
        std::time::Instant::now() + crate::media_decode::VIDEO_STILL_TIMEOUT,
    )
}

pub(crate) fn probe_video_file(
    path: &Path,
    deadline: std::time::Instant,
) -> Result<(MediaInfo, f32, VideoStart)> {
    let command = probe_command(&MediaLocation::SingleVideo(
        path.to_owned(),
        VideoStart::default(),
    ));
    let output = crate::ffmpeg_pipe::run_command_bounded(command, 1024 * 1024, deadline)
        .context("Could not probe the video with ffprobe")?;
    anyhow::ensure!(output.status.success(), "ffprobe failed: {}", output.stderr);
    let report = ProbeReport::read(&output.stdout)?;
    let stream = report
        .streams
        .iter()
        .find(|stream| stream.is_picture())
        .context("No video track.")?;
    let pixel_aspect = displayed_pixel_aspect(stream);
    let micros = |value: &Option<String>| {
        let seconds = value.as_ref()?.parse::<f64>().ok()?;
        seconds
            .is_finite()
            .then(|| (seconds * 1_000_000.0).round() as i64)
    };
    let origin_us = micros(&report.format.start_time).unwrap_or(0);
    let start = VideoStart {
        origin_us,
        picture_us: micros(&stream.start_time).unwrap_or(origin_us),
    };
    Ok((media_info_from_report(report), pixel_aspect, start))
}

fn displayed_pixel_aspect(stream: &ProbeStream) -> f32 {
    let Some((width, height)) = stream
        .sample_aspect_ratio
        .as_deref()
        .and_then(|ratio| ratio.split_once(':'))
    else {
        return 1.0;
    };
    let (Ok(width), Ok(height)) = (width.parse::<u32>(), height.parse::<u32>()) else {
        return 1.0;
    };
    if width == 0 || height == 0 {
        return 1.0;
    }
    // Rotate the pixel axes too, even for a square frame.
    let rotation = spatial_api::display_matrix_rotation(&stream.side_data_list);
    let (width, height) = spatial_api::displayed_video_dimensions(width, height, rotation);
    width as f32 / height as f32
}

fn probe_entries() -> String {
    format!(
        "stream=index,codec_type,codec_name,pix_fmt,color_range,color_space,chroma_location,width,height,start_time,sample_aspect_ratio,avg_frame_rate,r_frame_rate\
         :frame=stream_index:frame_side_data=rotation,displaymatrix\
         :stream_tags=language,title,alpha_mode\
         :stream_disposition=default,attached_pic\
         :{}\
         :format=duration,size,start_time",
        spatial_api::FFPROBE_DISPLAY_MATRIX_ENTRIES
    )
}

fn probe_command(location: &MediaLocation) -> Command {
    let entries = probe_entries();
    let mut command = Command::new("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-read_intervals",
            "%+#1",
            "-show_entries",
            &entries,
            "-of",
            "json",
        ])
        .args(location.input_arguments());
    command
}

fn probe_media(location: &MediaLocation) -> Result<MediaInfo> {
    // Cache the installed FFmpeg's output options off the viewer thread.
    crate::video_frame::passthrough_args();
    let output = probe_command(location)
        .output()
        .context("failed to start ffprobe from PATH")?;
    if !output.status.success() {
        bail!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let report: ProbeReport =
        ProbeReport::read(&output.stdout).context("ffprobe wrote unreadable JSON")?;
    Ok(media_info_from_report(report))
}

/// Reads an image's size on disk and, from its header alone, its dimensions
/// and format. A header the viewer cannot read leaves the picture out.
fn probe_image(path: &Path) -> Result<MediaInfo> {
    let (file, metadata) = open_regular_image_file(path)?;
    let mut reader = ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    if let (None, Ok(format)) = (reader.format(), ImageFormat::from_path(path)) {
        reader.set_format(format);
    }
    let video = reader.format().and_then(|format| {
        let (width, height) = reader.into_dimensions().ok()?;
        Some(VideoStreamInfo {
            stream_index: 0,
            codec: image_format_name(format),
            width,
            height,
            frame_rate: None,
            // Only playback asks.
            native: None,
            chroma: None,
        })
    });
    Ok(MediaInfo {
        video,
        audio_tracks: Vec::new(),
        subtitle_tracks: Vec::new(),
        duration_seconds: None,
        size_bytes: Some(metadata.len()),
        start_seconds: 0.0,
        playback: None,
    })
}

fn media_info_from_report(report: ProbeReport) -> MediaInfo {
    let mut audio_tracks = Vec::new();
    let mut subtitle_tracks = Vec::new();
    let mut video = None;
    for stream in report.streams {
        let tracks = match stream.codec_type.as_str() {
            "audio" => &mut audio_tracks,
            "subtitle" => &mut subtitle_tracks,
            // Cover art rides along as a one-frame video stream.
            "video" if video.is_none() && stream.is_picture() => {
                let frame_rate = stream
                    .avg_frame_rate
                    .as_deref()
                    .and_then(parse_frame_rate)
                    .or_else(|| stream.r_frame_rate.as_deref().and_then(parse_frame_rate));
                let rotation = spatial_api::display_matrix_rotation(&stream.side_data_list);
                let (width, height) = spatial_api::displayed_video_dimensions(
                    stream.width.unwrap_or(0),
                    stream.height.unwrap_or(0),
                    rotation,
                );
                let fmt = stream.pix_fmt.as_deref().unwrap_or_default();
                let location = stream.chroma_location.as_deref().unwrap_or("center");
                let chroma = crate::video_frame::rotated_chroma(
                    fmt,
                    location,
                    UVec2::new(stream.width.unwrap_or(0), stream.height.unwrap_or(0)),
                    rotation,
                    stream
                        .side_data_list
                        .iter()
                        .find_map(|side| side.get("displaymatrix")?.as_str()),
                );
                // VP8 and VP9 have their alpha on the side, and say so in a tag.
                let native = if stream.tags.alpha_mode.is_none() {
                    crate::video_frame::Native::new(
                        fmt,
                        location,
                        stream.color_range.as_deref().unwrap_or_default(),
                        stream.color_space.as_deref().unwrap_or_default(),
                        chroma,
                    )
                } else {
                    None
                };
                video = Some(VideoStreamInfo {
                    stream_index: stream.index,
                    codec: stream.codec_name,
                    width,
                    height,
                    frame_rate,
                    native,
                    chroma,
                });
                continue;
            }
            _ => continue,
        };
        tracks.push(MediaTrack {
            stream_index: stream.index,
            kind_index: tracks.len(),
            codec: stream.codec_name,
            language: stream.tags.language.filter(|language| language != "und"),
            title: stream.tags.title,
            default: stream.disposition.default != 0,
        });
    }
    MediaInfo {
        video,
        audio_tracks,
        subtitle_tracks,
        duration_seconds: report
            .format
            .duration
            .and_then(|duration| duration.parse::<f32>().ok())
            .filter(|duration| duration.is_finite() && *duration > 0.0),
        size_bytes: report.format.size.and_then(|size| size.parse().ok()),
        start_seconds: report
            .format
            .start_time
            .and_then(|start| start.parse().ok())
            .unwrap_or(0.0),
        playback: None,
    }
}

/// Parses ffprobe's rational rate (`30000/1001`), rejecting the `0/0` it
/// reports for an unknown rate.
fn parse_frame_rate(rate: &str) -> Option<f32> {
    let (numerator, denominator) = rate.trim().split_once('/')?;
    let fps = numerator.parse::<f64>().ok()? / denominator.parse::<f64>().ok()?;
    (fps.is_finite() && fps > 0.0).then_some(fps as f32)
}

/// English name of an ISO 639-2 code for the languages releases commonly
/// carry; any other code shows as itself.
fn language_name(code: &str) -> String {
    let name = match code {
        "eng" | "en" => "English",
        "jpn" | "ja" => "Japanese",
        "fre" | "fra" | "fr" => "French",
        "ger" | "deu" | "de" => "German",
        "spa" | "es" => "Spanish",
        "ita" | "it" => "Italian",
        "por" | "pt" => "Portuguese",
        "rus" | "ru" => "Russian",
        "chi" | "zho" | "zh" => "Chinese",
        "kor" | "ko" => "Korean",
        "ara" | "ar" => "Arabic",
        "hin" | "hi" => "Hindi",
        "pol" | "pl" => "Polish",
        "dut" | "nld" | "nl" => "Dutch",
        "swe" | "sv" => "Swedish",
        "tur" | "tr" => "Turkish",
        "vie" | "vi" => "Vietnamese",
        "tha" | "th" => "Thai",
        "ind" | "id" => "Indonesian",
        _ => return code.to_owned(),
    };
    name.to_owned()
}

#[derive(Deserialize)]
struct ProbeReport {
    #[serde(default)]
    frames: Vec<ProbeFrame>,
    #[serde(default)]
    streams: Vec<ProbeStream>,
    #[serde(default)]
    format: ProbeFormat,
}

#[derive(Deserialize)]
struct ProbeFrame {
    stream_index: usize,
    #[serde(default)]
    side_data_list: Vec<serde_json::Value>,
}

impl ProbeReport {
    fn read(bytes: &[u8]) -> Result<Self> {
        let mut report: Self = serde_json::from_slice(bytes)?;
        // H.264 display orientation SEI can exist only on the decoded
        // picture. ffprobe reads a single packet for that case.
        for frame in report.frames.drain(..) {
            if spatial_api::display_matrix_rotation(&frame.side_data_list).is_some() {
                if let Some(stream) = report
                    .streams
                    .iter_mut()
                    .find(|s| s.index == frame.stream_index)
                {
                    stream.side_data_list = frame.side_data_list;
                }
            }
        }
        Ok(report)
    }
}

#[derive(Deserialize)]
struct ProbeStream {
    index: usize,
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    codec_name: String,
    pix_fmt: Option<String>,
    color_range: Option<String>,
    color_space: Option<String>,
    chroma_location: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    start_time: Option<String>,
    sample_aspect_ratio: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    #[serde(default)]
    tags: ProbeTags,
    #[serde(default)]
    disposition: ProbeDisposition,
    #[serde(default)]
    side_data_list: Vec<serde_json::Value>,
}

impl ProbeStream {
    fn is_picture(&self) -> bool {
        self.codec_type == "video" && self.disposition.attached_pic == 0
    }
}

#[derive(Deserialize, Default)]
struct ProbeTags {
    language: Option<String>,
    title: Option<String>,
    #[serde(alias = "ALPHA_MODE")]
    alpha_mode: Option<String>,
}

#[derive(Deserialize, Default)]
struct ProbeDisposition {
    #[serde(default)]
    default: u8,
    #[serde(default)]
    attached_pic: u8,
}

/// ffprobe reports these numbers as strings.
#[derive(Deserialize, Default)]
struct ProbeFormat {
    duration: Option<String>,
    size: Option<String>,
    start_time: Option<String>,
}

#[cfg(test)]
mod revision_tests {
    use super::*;

    fn ready() -> MediaProbe {
        MediaProbe::Ready(Arc::new(MediaInfo {
            video: None,
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
            duration_seconds: None,
            size_bytes: None,
            start_seconds: 0.0,
            playback: None,
        }))
    }

    fn media(rev: u64, streamed: bool) -> HashMap<Arc<str>, ProbedMedia> {
        HashMap::from([(
            Arc::from("point:k1"),
            ProbedMedia {
                path: PathBuf::from("/m/a.mp4"),
                point_key: Some("k1".to_owned()),
                session_id: None,
                primary_rev: rev,
                streamed,
            },
        )])
    }

    #[test]
    fn stale_completions_cannot_replace_a_new_pending_probe() {
        let client = SpatialApiClient::new("http://127.0.0.1:9");
        let key = Arc::<str>::from("point:k1");
        let path = PathBuf::from("/m/a.mp4");
        let mut probes = MediaProbes::default();
        probes.set_media(client.clone(), media(0, false));
        probes.probes.insert(key.clone(), MediaProbe::Pending);
        probes.completed.push(ProbeResult {
            key: key.clone(),
            path: path.clone(),
            media: probes.media.get(&key).cloned(),
            result: Err("stale failure".into()),
        });
        probes.set_media(client, media(1, false));
        probes.probes.insert(key.clone(), MediaProbe::Pending);
        probes.receive();
        assert!(matches!(probes.get(&key), Some(MediaProbe::Pending)));

        probes.completed.push(ProbeResult {
            key: key.clone(),
            path: path.clone(),
            media: probes.media.get(&key).cloned(),
            result: Err("current failure".into()),
        });
        probes.receive();
        assert!(matches!(probes.get(&key), Some(MediaProbe::Failed)));

        // The disk it is on may be back when it is next asked about.
        bevy::tasks::AsyncComputeTaskPool::get_or_init(bevy::tasks::TaskPool::default);
        probes.request(&key, &path);
        assert!(matches!(probes.get(&key), Some(MediaProbe::Pending)));
    }

    #[test]
    fn a_poster_keeps_the_probe_until_the_primary_changes() {
        use crate::download_folder::probed_media;

        let client = SpatialApiClient::new("http://127.0.0.1:9");
        let mut point: spatial_api::ProjectionPoint = serde_json::from_value(serde_json::json!({
            "image_id": 1, "point_key": "k1", "path": "/m/a.mp4", "position": [0, 0, 0],
            "media_type": "video", "coordinate_labels": [null, null, null], "media_rev": 1
        }))
        .unwrap();
        assert_eq!(point.primary_rev, 0);
        assert_eq!(point.playback_revision(), 1);
        point.primary_rev = 1;

        let catalog_media =
            |point: &spatial_api::ProjectionPoint| probed_media(std::slice::from_ref(point), None);
        let mut probes = MediaProbes::default();
        probes.set_media(client.clone(), catalog_media(&point));
        probes.probes.insert(Arc::from("point:k1"), ready());

        point.media_rev += 1;
        point.face_path = Some("/m/poster.jpg".into());
        probes.set_media(client.clone(), catalog_media(&point));
        assert!(probes.get("point:k1").is_some());

        point.media_rev += 1;
        point.primary_rev += 1;
        point.face_path = None;
        probes.set_media(client, catalog_media(&point));
        assert!(probes.get("point:k1").is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from ffprobe's report on a dual-audio episode with three
    /// subtitle tracks and cover art.
    const EPISODE_REPORT: &str = r#"{
        "streams": [
            {"index": 0, "codec_name": "hevc", "codec_type": "video", "width": 1920, "height": 1080,
             "r_frame_rate": "24000/1001", "avg_frame_rate": "24000/1001", "pix_fmt": "yuv420p10le", "color_space":"bt709",
             "disposition": {"default": 1, "attached_pic": 0}, "tags": {"title": "Presented By EMBER"}},
            {"index": 1, "codec_name": "aac", "codec_type": "audio",
             "disposition": {"default": 1, "attached_pic": 0}, "tags": {"language": "eng", "title": "Golumpa@FUNI"}},
            {"index": 2, "codec_name": "ac3", "codec_type": "audio",
             "disposition": {"default": 0, "attached_pic": 0}, "tags": {"language": "jpn"}},
            {"index": 3, "codec_name": "ass", "codec_type": "subtitle",
             "disposition": {"default": 1, "attached_pic": 0}, "tags": {"language": "eng", "title": "Signs & Song@EMBER"}},
            {"index": 4, "codec_name": "ass", "codec_type": "subtitle",
             "disposition": {"default": 0, "attached_pic": 0}, "tags": {"language": "eng", "title": "Dialogue@MTBB"}},
            {"index": 5, "codec_name": "hdmv_pgs_subtitle", "codec_type": "subtitle",
             "disposition": {"default": 0, "attached_pic": 0}, "tags": {"language": "jpn"}},
            {"index": 11, "codec_name": "mjpeg", "codec_type": "video", "width": 600, "height": 800,
             "r_frame_rate": "90000/1", "avg_frame_rate": "0/0",
             "disposition": {"default": 0, "attached_pic": 1}}
        ],
        "format": {"duration": "1441.500000", "size": "851673088", "start_time": "0.042000"}
    }"#;

    fn episode() -> MediaInfo {
        media_info_from_report(serde_json::from_str(EPISODE_REPORT).expect("valid report"))
    }

    #[test]
    fn a_report_splits_into_picture_sound_and_subtitle_tracks() {
        let info = episode();
        let video = info.video.as_ref().expect("has a picture");
        assert_eq!(
            (video.stream_index, video.width, video.height),
            (0, 1920, 1080)
        );
        assert!((video.frame_rate.expect("has a rate") - 23.976).abs() < 1e-3);
        assert_eq!(info.audio_tracks.len(), 2);
        assert_eq!(info.subtitle_tracks.len(), 3);
        assert_eq!(info.subtitle_tracks[1].kind_index, 1);
        assert_eq!(info.duration_seconds, Some(1441.5));
        assert_eq!(info.size_bytes, Some(851_673_088));
        assert_eq!(info.start_seconds, 0.042);
    }

    #[test]
    fn only_a_stream_known_to_have_no_alpha_is_opaque() {
        let opaque = |report: &str| {
            let info = media_info_from_report(serde_json::from_str(report).unwrap());
            info.video.unwrap().native.is_some()
        };
        assert!(opaque(EPISODE_REPORT));
        for format in [
            "yuva420p", "gbrap", "bgra", "rgba64le", "argb", "pal8", "ya8", "ayuv",
        ] {
            assert!(!opaque(&EPISODE_REPORT.replace("yuv420p10le", format)));
        }
        assert!(!opaque(&EPISODE_REPORT.replace("pix_fmt", "unknown")));
        let tagged = EPISODE_REPORT.replace(
            r#"{"title": "Presented By EMBER"}"#,
            r#"{"alpha_mode": "1"}"#,
        );
        assert!(!opaque(&tagged));
    }

    #[test]
    fn default_tracks_follow_the_file_flags() {
        let info = episode();
        assert_eq!(
            info.default_audio_track().map(|track| track.stream_index),
            Some(1)
        );
        assert_eq!(
            info.default_subtitle_track()
                .map(|track| track.stream_index),
            Some(3)
        );

        let mut unflagged = episode();
        for track in unflagged
            .audio_tracks
            .iter_mut()
            .chain(&mut unflagged.subtitle_tracks)
        {
            track.default = false;
        }
        assert_eq!(
            unflagged
                .default_audio_track()
                .map(|track| track.stream_index),
            Some(1)
        );
        assert_eq!(unflagged.default_subtitle_track(), None);
    }

    #[test]
    fn tracks_are_labelled_by_language_and_title() {
        let info = episode();
        assert_eq!(info.audio_tracks[0].label(), "English (Golumpa@FUNI)");
        assert_eq!(info.audio_tracks[1].label(), "Japanese");
        assert!(!info.subtitle_tracks[2].is_text_subtitle());
        assert!(info.subtitle_tracks[0].is_text_subtitle());
    }

    #[test]
    fn mirrored_video_chroma_follows_both_display_axes() {
        for (matrix, origin) in [
            ([1, 0, 0, 1], [0, 0]),
            ([-1, 0, 0, 1], [256, 0]),
            ([1, 0, 0, -1], [0, 256]),
            ([-1, 0, 0, -1], [256, 256]),
            ([0, 1, 1, 0], [0, 0]),
            ([0, 1, -1, 0], [256, 0]),
            ([0, -1, 1, 0], [0, 256]),
            ([0, -1, -1, 0], [256, 256]),
        ] {
            let [a, b, c, d] = matrix.map(|n| n * 65536);
            let report = serde_json::from_value(serde_json::json!({"streams":[{
                "index":0, "codec_type":"video", "width":320, "height":180, "pix_fmt":"yuv420p",
                "chroma_location":"topleft", "side_data_list":[{
                    "displaymatrix":format!("00000000: {a} {b} 0\n00000001: {c} {d} 0")
                }]
            }]}))
            .unwrap();
            let info = media_info_from_report(report).video.unwrap();
            assert_eq!(
                info.native.unwrap().planes.origin,
                origin.map(|n| n as f32 / 256.),
                "{matrix:?}"
            );
        }
    }

    #[test]
    fn square_video_frames_also_rotate_their_pixel_axes() {
        let stream: ProbeStream = serde_json::from_str(
            r#"{
            "index": 0, "width": 720, "height": 720, "sample_aspect_ratio": "2:1",
            "side_data_list": [{"rotation": 90}]
        }"#,
        )
        .unwrap();
        assert_eq!(displayed_pixel_aspect(&stream), 0.5);
    }

    #[test]
    fn frame_rates_reject_the_unknown_rate() {
        assert_eq!(parse_frame_rate("0/0"), None);
        assert_eq!(parse_frame_rate("30/1"), Some(30.0));
    }
}

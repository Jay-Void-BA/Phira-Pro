mod dialog;
pub(super) use dialog::ImportDialog;

use anyhow::{anyhow, ensure, Context, Result};
use prpr::{
    core::BpmList,
    info::{ChartFormat, ChartInfo},
    judge::X_DIFF_MAX,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufReader, Cursor, Read, Seek, Write},
    path::Path,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

const MAX_LANES: usize = 32;
const MAX_CHART_SIZE: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_CHART_SIZE: u64 = 64 * 1024 * 1024;
const MAX_ASSET_SIZE: u64 = 256 * 1024 * 1024;
const AUDIO_EXTS: &[&str] = &["ogg", "mp3", "wav", "flac", "aac"];
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "gif"];

const MALODY_SLIDE_CENTER: f64 = 128.0;
const DEFAULT_SLIDE_WIDTH: f64 = 64.0;
const DEFAULT_SLIDE_PLAYFIELD_WIDTH: f32 = 1200.0;
const MIN_SLIDE_PLAYFIELD_WIDTH: f32 = 100.0;
const MAX_SLIDE_PLAYFIELD_WIDTH: f32 = 1350.0;
const DEFAULT_SLIDE_SAMPLE_MS: f32 = 62.5;
const MIN_SLIDE_SAMPLE_MS: f32 = 10.0;
const MAX_SLIDE_SAMPLE_MS: f32 = 500.0;
const MAX_DRAGS_PER_SLIDE: usize = 4096;

pub(super) struct LanePackage {
    archive: ZipArchive<BufReader<File>>,
    difficulties: Vec<Difficulty>,
}

struct Difficulty {
    info: ChartInfo,
    content: ChartContent,
    audio: String,
    cover: Option<String>,
}

enum ChartContent {
    Lanes { lanes: usize, notes: Vec<LaneNote> },
    Slide { notes: Vec<SlideNote> },
}

impl Difficulty {
    fn lanes(&self) -> Option<usize> {
        match &self.content {
            ChartContent::Lanes { lanes, .. } => Some(*lanes),
            ChartContent::Slide { .. } => None,
        }
    }

    fn is_slide(&self) -> bool {
        matches!(self.content, ChartContent::Slide { .. })
    }
}

struct LaneNote {
    lane: usize,
    start: f64,
    end: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
struct SlidePoint {
    time: f64,
    x: f64,
    w: f64,
}

#[derive(Clone, Debug)]
enum SlideNoteKind {
    Tap,
    Drag,
    Flick,
    StraightHold { end: f64 },
    SlantedHold { points: Vec<SlidePoint> },
}

#[derive(Clone, Debug)]
struct SlideNote {
    start: f64,
    x: f64,
    w: f64,
    kind: SlideNoteKind,
}

pub(super) struct Layout {
    positions: Vec<f32>,
    playfield_width: f32,
    sample_ms: f32,
    line_y: f32,
    speed: f32,
}

impl Layout {
    fn default_for(difficulty: &Difficulty) -> Self {
        let positions = match difficulty.lanes() {
            Some(lanes) => Self::evenly_spaced(lanes, 1200. / lanes as f32),
            None => Vec::new(),
        };
        Self {
            positions,
            playfield_width: DEFAULT_SLIDE_PLAYFIELD_WIDTH,
            sample_ms: DEFAULT_SLIDE_SAMPLE_MS,
            line_y: -300.,
            speed: 12.,
        }
    }

    fn evenly_spaced(lanes: usize, spacing: f32) -> Vec<f32> {
        (0..lanes).map(|i| (i as f32 - (lanes - 1) as f32 / 2.) * spacing).collect()
    }

    fn validate_positions(positions: &[f32], lanes: usize) -> bool {
        positions.len() == lanes && positions.iter().all(|x| (-675. ..=675.).contains(x)) && positions.windows(2).all(|pair| pair[0] < pair[1])
    }

    fn validate_playfield_width(width: f32) -> bool {
        width.is_finite() && (MIN_SLIDE_PLAYFIELD_WIDTH..=MAX_SLIDE_PLAYFIELD_WIDTH).contains(&width)
    }

    fn validate_sample_ms(sample_ms: f32) -> bool {
        sample_ms.is_finite() && (MIN_SLIDE_SAMPLE_MS..=MAX_SLIDE_SAMPLE_MS).contains(&sample_ms)
    }
}

fn extension(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn archive_key(name: &str) -> Option<String> {
    let name = name.replace('\\', "/");
    let parts: Vec<_> = name.split('/').filter(|&part| part != ".").collect();
    if parts.iter().any(|part| part.is_empty() || *part == ".." || part.contains(':')) {
        return None;
    }
    Some(parts.join("/").to_lowercase())
}

fn find_asset(names: &HashMap<String, String>, chart: &str, name: &str, extensions: &[&str]) -> Option<String> {
    let key = archive_key(name.trim())?;
    if !extensions.contains(&extension(&key).as_str()) {
        return None;
    }
    let chart = archive_key(chart)?;
    chart
        .rsplit_once('/')
        .and_then(|(dir, _)| names.get(&format!("{dir}/{key}")))
        .or_else(|| names.get(&key))
        .cloned()
}

pub(super) fn has_lane_entries<R: Read + Seek>(archive: &ZipArchive<R>) -> bool {
    archive.file_names().any(|name| matches!(extension(name).as_str(), "osu" | "mc"))
}

impl LanePackage {
    pub(super) fn read(mut archive: ZipArchive<BufReader<File>>) -> Result<Self> {
        let names = archive
            .file_names()
            .filter_map(|name| archive_key(name).map(|key| (key, name.to_owned())))
            .collect::<HashMap<_, _>>();
        let mut chart_names = names
            .values()
            .filter_map(|name| match extension(name).as_str() {
                "osu" => Some((name, parse_osu as fn(&str) -> Result<Option<Difficulty>>)),
                "mc" => Some((name, parse_malody as fn(&str) -> Result<Option<Difficulty>>)),
                _ => None,
            })
            .collect::<Vec<_>>();
        chart_names.sort_unstable_by_key(|&(name, _)| name);
        let mut difficulties = Vec::new();
        let mut first_error = None;
        let mut total_size = 0;
        for (name, parse) in chart_names {
            let parsed = (|| {
                let entry = archive.by_name(name)?;
                ensure!(entry.size() <= MAX_CHART_SIZE, "Chart data exceeds 16 MiB");
                let mut source = String::new();
                entry.take(MAX_CHART_SIZE + 1).read_to_string(&mut source)?;
                ensure!(source.len() as u64 <= MAX_CHART_SIZE, "Chart data exceeds 16 MiB");
                total_size += source.len() as u64;
                ensure!(total_size <= MAX_TOTAL_CHART_SIZE, "Archive chart data exceeds 64 MiB");
                let Some(mut chart) = parse(source.trim_start_matches('\u{feff}'))? else {
                    return Ok(None);
                };
                chart.audio = find_asset(&names, name, &chart.audio, AUDIO_EXTS).context("Missing or unsupported chart audio")?;
                chart.cover = chart.cover.and_then(|cover| find_asset(&names, name, &cover, IMAGE_EXTS));
                Ok::<_, anyhow::Error>(Some(chart))
            })();
            match parsed {
                Ok(Some(chart)) => difficulties.push(chart),
                Ok(None) => {}
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
            if total_size > MAX_TOTAL_CHART_SIZE {
                break;
            }
        }
        if difficulties.is_empty() {
            return Err(first_error.unwrap_or_else(|| anyhow!("No osu!mania, Malody Key, or Malody Slide difficulty found")));
        }
        difficulties.sort_by(|a, b| {
            fn sort_key(d: &Difficulty) -> (u8, usize, &str) {
                match d.lanes() {
                    Some(lanes) => (0, lanes, d.info.level.as_str()),
                    None => (1, 0, d.info.level.as_str()),
                }
            }
            sort_key(a).cmp(&sort_key(b))
        });
        Ok(Self { archive, difficulties })
    }

    pub(super) fn convert(mut self, index: usize, layout: Layout) -> Result<File> {
        let chart = &self.difficulties[index];
        let mut info = chart.info.clone();
        info.music = format!("audio.{}", extension(&chart.audio));
        if let Some(cover) = &chart.cover {
            info.illustration = format!("cover.{}", extension(cover));
        }
        let rpe = match &chart.content {
            ChartContent::Lanes { notes, .. } => rpe_chart(&info, notes, &layout),
            ChartContent::Slide { notes } => rpe_slide_chart(&info, notes, &layout),
        };
        let mut output = ZipWriter::new(tempfile::tempfile()?);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        output.start_file("info.yml", options)?;
        serde_yaml::to_writer(&mut output, &info)?;
        output.start_file(&info.chart, options)?;
        serde_json::to_writer(&mut output, &rpe)?;
        copy_asset(&mut self.archive, &mut output, &chart.audio, &info.music)?;
        if let Some(cover) = &chart.cover {
            copy_asset(&mut self.archive, &mut output, cover, &info.illustration)?;
        } else {
            output.start_file(&info.illustration, options)?;
            let mut png = Cursor::new(Vec::new());
            image::RgbImage::from_pixel(16, 9, image::Rgb([25, 30, 39])).write_to(&mut png, image::ImageFormat::Png)?;
            output.write_all(png.get_ref())?;
        }
        let mut output = output.finish()?;
        output.rewind()?;
        Ok(output)
    }
}

fn copy_asset(archive: &mut ZipArchive<BufReader<File>>, output: &mut ZipWriter<File>, source: &str, target: &str) -> Result<()> {
    let entry = archive.by_name(source)?;
    ensure!(entry.size() <= MAX_ASSET_SIZE, "Chart asset exceeds 256 MiB");
    output.start_file(target, SimpleFileOptions::default())?;
    let size = io::copy(&mut entry.take(MAX_ASSET_SIZE + 1), output)?;
    ensure!(size <= MAX_ASSET_SIZE, "Chart asset exceeds 256 MiB");
    Ok(())
}

fn chart_info(name: &str, artist: &str, charter: &str, level: &str, preview_ms: f64) -> ChartInfo {
    let mut info = ChartInfo::default();
    for (dst, src) in [
        (&mut info.name, name),
        (&mut info.composer, artist),
        (&mut info.charter, charter),
        (&mut info.level, level),
    ] {
        if !src.trim().is_empty() {
            *dst = src.trim().to_owned();
        }
    }
    info.format = Some(ChartFormat::Rpe);
    info.preview_start = (preview_ms.max(0.) / 1000.) as f32;
    info.use_rpe_170_speed = Some(false);
    info.use_rpen = Some(false);
    info
}

fn parse_osu(source: &str) -> Result<Option<Difficulty>> {
    let mut section = "";
    let mut properties = HashMap::new();
    let mut objects = Vec::new();
    let mut cover = None;
    for line in source.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with("//")) {
        if let Some(name) = line.strip_prefix('[').and_then(|it| it.strip_suffix(']')) {
            section = name;
            continue;
        }
        match section {
            "HitObjects" => objects.push(line),
            "Events" => {
                if let Some(rest) = line.strip_prefix("0,0,").or_else(|| line.strip_prefix("Background,0,")) {
                    let name = if let Some(rest) = rest.trim_start().strip_prefix('"') {
                        rest.split('"').next()
                    } else {
                        rest.split(',').next()
                    };
                    cover = cover.or_else(|| name.map(str::to_owned));
                }
            }
            _ => {
                if let Some((key, value)) = line.split_once(':') {
                    properties.insert((section, key.trim()), value.trim());
                }
            }
        }
    }
    let get = |key, name| properties.get(&(key, name)).copied().unwrap_or_default();
    if get("General", "Mode") != "3" {
        return Ok(None);
    }
    let lanes = get("Difficulty", "CircleSize").parse::<f64>().context("Invalid osu!mania key count")?;
    ensure!(lanes.fract() == 0. && (1. ..=MAX_LANES as f64).contains(&lanes), "Invalid osu!mania key count");
    let lanes = lanes as usize;
    let mut notes = Vec::new();
    for line in objects {
        let fields: Vec<_> = line.split(',').collect();
        ensure!(fields.len() >= 5, "Invalid osu!mania hit object");
        let kind: u8 = fields[3].trim().parse().context("Invalid osu!mania hit object type")?;
        if kind & (128 | 1) == 0 {
            continue;
        }
        let x: i64 = fields[0].trim().parse().context("Invalid osu!mania note column")?;
        let start = fields[2].trim().parse::<f64>().context("Invalid osu!mania note time")? / 1000.;
        let end = if kind & 128 != 0 {
            let end = fields
                .get(5)
                .and_then(|tail| tail.split(':').next())
                .context("Missing osu!mania hold end time")?;
            Some(end.trim().parse::<f64>().context("Invalid osu!mania hold end time")? / 1000.)
        } else {
            None
        };
        notes.push(LaneNote {
            lane: (x.clamp(0, 511) as usize) * lanes / 512,
            start,
            end,
        });
    }
    validate_notes(&mut notes, lanes)?;
    let localized = |unicode, fallback| {
        let value = get("Metadata", unicode);
        if value.is_empty() {
            get("Metadata", fallback)
        } else {
            value
        }
    };
    let info = chart_info(
        localized("TitleUnicode", "Title"),
        localized("ArtistUnicode", "Artist"),
        get("Metadata", "Creator"),
        get("Metadata", "Version"),
        get("General", "PreviewTime").parse().unwrap_or_default(),
    );
    Ok(Some(Difficulty {
        info,
        content: ChartContent::Lanes { lanes, notes },
        audio: get("General", "AudioFilename").trim_matches('"').to_owned(),
        cover,
    }))
}

#[derive(Deserialize)]
struct MalodyChart {
    meta: Value,
    #[serde(default)]
    time: Vec<MalodyTiming>,
    #[serde(default)]
    note: Vec<MalodyNote>,
}

#[derive(Deserialize)]
struct MalodyTiming {
    beat: [i64; 3],
    bpm: f64,
}

#[derive(Deserialize)]
struct MalodySlideSeg {
    beat: [i64; 3],
    #[serde(default)]
    x: f64,
    w: Option<f64>,
}

#[derive(Deserialize)]
struct MalodyNote {
    beat: [i64; 3],
    endbeat: Option<[i64; 3]>,
    column: Option<usize>,
    x: Option<f64>,
    w: Option<f64>,
    #[serde(rename = "type", default)]
    kind: u8,
    dir: Option<i64>,
    #[serde(default)]
    seg: Vec<MalodySlideSeg>,
    sound: Option<String>,
    #[serde(default)]
    offset: f64,
}

fn malody_beat([whole, numerator, denominator]: [i64; 3]) -> Result<f64> {
    ensure!(denominator > 0, "Invalid Malody beat denominator");
    Ok(whole as f64 + numerator as f64 / denominator as f64)
}

fn parse_malody_tempo(chart: &MalodyChart) -> Result<BpmList> {
    let mut tempos = chart
        .time
        .iter()
        .map(|point| {
            ensure!(point.bpm > 0. && point.bpm.is_finite(), "Invalid Malody BPM");
            Ok((malody_beat(point.beat)?, point.bpm))
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(!tempos.is_empty(), "Missing Malody BPM");
    tempos.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(BpmList::new(tempos))
}

fn malody_info(meta: &Value) -> ChartInfo {
    let song = &meta["song"];
    let song_text = |preferred, fallback| {
        song[preferred]
            .as_str()
            .filter(|it| !it.is_empty())
            .or_else(|| song[fallback].as_str())
            .unwrap_or_default()
    };
    chart_info(
        song_text("titleorg", "title"),
        song_text("artistorg", "artist"),
        meta["creator"].as_str().unwrap_or_default(),
        meta["version"].as_str().unwrap_or_default(),
        meta["preview"].as_f64().unwrap_or_default(),
    )
}

fn parse_malody(source: &str) -> Result<Option<Difficulty>> {
    let chart: MalodyChart = serde_json::from_str(source).context("Invalid Malody chart")?;
    match chart.meta["mode"].as_i64() {
        Some(0) => parse_malody_key(&chart),
        Some(7) => parse_malody_slide(&chart),
        _ => Ok(None),
    }
}

fn parse_malody_key(chart: &MalodyChart) -> Result<Option<Difficulty>> {
    let lanes = chart.meta["mode_ext"]["column"]
        .as_u64()
        .filter(|&n| (1..=MAX_LANES as u64).contains(&n))
        .context("Invalid Malody key count")? as usize;
    let mut tempo = parse_malody_tempo(chart)?;
    let backing = chart
        .note
        .iter()
        .find(|note| note.kind == 1 && note.column.is_none() && note.sound.is_some())
        .context("Missing Malody backing track")?;
    let audio_time = tempo.time_beats(malody_beat(backing.beat)?) + backing.offset / 1000.;
    let mut notes = Vec::new();
    for note in &chart.note {
        if let Some(lane) = note.column {
            let start = tempo.time_beats(malody_beat(note.beat)?) - audio_time;
            let end = note
                .endbeat
                .map(|beat| Ok::<_, anyhow::Error>(tempo.time_beats(malody_beat(beat)?) - audio_time))
                .transpose()?;
            notes.push(LaneNote { lane, start, end });
        }
    }
    validate_notes(&mut notes, lanes)?;
    Ok(Some(Difficulty {
        info: malody_info(&chart.meta),
        content: ChartContent::Lanes { lanes, notes },
        audio: backing.sound.clone().unwrap_or_default(),
        cover: chart.meta["background"].as_str().map(str::to_owned),
    }))
}

fn parse_malody_slide(chart: &MalodyChart) -> Result<Option<Difficulty>> {
    let mut tempo = parse_malody_tempo(chart)?;
    let (audio, audio_time) = if let Some(backing) = chart
        .note
        .iter()
        .find(|note| note.kind == 1 && note.x.is_none() && note.column.is_none() && note.sound.is_some())
        .or_else(|| chart.note.iter().find(|note| note.kind == 1 && note.sound.is_some()))
    {
        (
            backing.sound.clone().unwrap_or_default(),
            tempo.time_beats(malody_beat(backing.beat)?) + backing.offset / 1000.,
        )
    } else if let Some(audio) = chart.meta["audio"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| chart.meta["song"]["file"].as_str().filter(|s| !s.trim().is_empty()))
    {
        (audio.to_owned(), chart.meta["offset"].as_f64().unwrap_or(0.) / 1000.)
    } else {
        return Err(anyhow!("Missing Malody backing track"));
    };

    let mut notes = Vec::new();
    for note in &chart.note {
        if note.kind == 1 || (note.x.is_none() && note.sound.is_some()) {
            continue;
        }
        let head_beat = malody_beat(note.beat)?;
        let start = tempo.time_beats(head_beat) - audio_time;
        let start_x = note.x.unwrap_or(0.);
        ensure!(start_x.is_finite(), "Invalid Malody Slide note position");
        let start_w = note.w.filter(|w| w.is_finite() && *w > 0.).unwrap_or(DEFAULT_SLIDE_WIDTH);

        let single_kind = || {
            if note.dir.is_some() {
                SlideNoteKind::Flick
            } else if note.kind == 4 {
                SlideNoteKind::Drag
            } else {
                SlideNoteKind::Tap
            }
        };

        let kind = if !note.seg.is_empty() {
            let mut segs = Vec::with_capacity(note.seg.len());
            for seg in &note.seg {
                let rel_beat = malody_beat(seg.beat)?;
                ensure!(rel_beat.is_finite() && rel_beat >= 0., "Invalid Malody Slide segment beat");
                ensure!(seg.x.is_finite(), "Invalid Malody Slide segment position");
                let seg_w = seg.w.filter(|w| w.is_finite() && *w > 0.);
                segs.push((head_beat + rel_beat, seg.x, seg_w));
            }
            segs.sort_by(|a, b| a.0.total_cmp(&b.0));

            let is_straight = segs.iter().all(|(_, rel_x, _)| rel_x.abs() <= 1e-6);
            let mut points = Vec::with_capacity(segs.len() + 1);
            points.push(SlidePoint {
                time: start,
                x: start_x,
                w: start_w,
            });
            let mut current_w = start_w;
            for (abs_beat, rel_x, seg_w) in segs {
                if let Some(w) = seg_w {
                    current_w = w;
                }
                let time = tempo.time_beats(abs_beat) - audio_time;
                points.push(SlidePoint {
                    time,
                    x: start_x + rel_x,
                    w: current_w,
                });
            }
            let end_time = points.last().unwrap().time;
            if is_straight {
                if end_time > start + 1e-9 {
                    SlideNoteKind::StraightHold { end: end_time }
                } else {
                    single_kind()
                }
            } else {
                SlideNoteKind::SlantedHold { points }
            }
        } else if let Some(endbeat) = note.endbeat {
            let end = tempo.time_beats(malody_beat(endbeat)?) - audio_time;
            if end > start + 1e-9 {
                SlideNoteKind::StraightHold { end }
            } else {
                single_kind()
            }
        } else {
            single_kind()
        };

        notes.push(SlideNote {
            start,
            x: start_x,
            w: start_w,
            kind,
        });
    }

    validate_slide_notes(&mut notes)?;
    Ok(Some(Difficulty {
        info: malody_info(&chart.meta),
        content: ChartContent::Slide { notes },
        audio,
        cover: chart.meta["background"].as_str().map(str::to_owned),
    }))
}

fn valid_chart_time(time: f64) -> bool {
    time.is_finite() && time.abs() < f64::from(i32::MAX) - 12.
}

fn validate_notes(notes: &mut [LaneNote], lanes: usize) -> Result<()> {
    ensure!(!notes.is_empty(), "Chart has no lane notes");
    for note in notes.iter() {
        ensure!(note.lane < lanes && valid_chart_time(note.start), "Invalid lane note");
        if let Some(end) = note.end {
            ensure!(valid_chart_time(end) && end > note.start, "Invalid lane hold end time");
        }
    }
    notes.sort_by(|a, b| a.start.total_cmp(&b.start));
    Ok(())
}

fn validate_slide_notes(notes: &mut [SlideNote]) -> Result<()> {
    ensure!(!notes.is_empty(), "Chart has no slide notes");
    for note in notes.iter() {
        ensure!(valid_chart_time(note.start) && note.x.is_finite() && note.w.is_finite() && note.w > 0., "Invalid slide note");
        match &note.kind {
            SlideNoteKind::StraightHold { end } => {
                ensure!(valid_chart_time(*end) && *end > note.start, "Invalid slide hold end time");
            }
            SlideNoteKind::SlantedHold { points } => {
                ensure!(points.len() >= 2, "Invalid slanted slide points");
                for pair in points.windows(2) {
                    ensure!(pair[1].time >= pair[0].time - 1e-9, "Unsorted slanted slide points");
                }
                for point in points {
                    ensure!(valid_chart_time(point.time) && point.x.is_finite() && point.w.is_finite() && point.w > 0., "Invalid slanted slide point");
                }
            }
            SlideNoteKind::Tap | SlideNoteKind::Drag | SlideNoteKind::Flick => {}
        }
    }
    notes.sort_by(|a, b| a.start.total_cmp(&b.start));
    Ok(())
}

fn eval_polyline(points: &[SlidePoint], time: f64) -> (f64, f64) {
    if time <= points[0].time {
        return (points[0].x, points[0].w);
    }
    let last = points.last().unwrap();
    if time >= last.time {
        return (last.x, last.w);
    }
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if time >= a.time && time <= b.time {
            let dt = b.time - a.time;
            if dt <= 1e-12 {
                return (b.x, b.w);
            }
            let u = ((time - a.time) / dt).clamp(0., 1.);
            return (a.x + (b.x - a.x) * u, a.w + (b.w - a.w) * u);
        }
    }
    (last.x, last.w)
}

/// Discretely sample a slanted Malody Slide hold into the Drag chain following its Tap head.
/// The caller emits a Tap at `points[0]`; this returns >= 1 Drag samples ending at `points.last()`.
fn sample_slanted_hold(points: &[SlidePoint], step_secs: f64) -> Vec<SlidePoint> {
    let head = points[0];
    let tail = *points.last().unwrap();
    let total_dt = tail.time - head.time;
    if total_dt <= 1e-9 {
        let mut drags = Vec::new();
        let mut prev_x = head.x;
        for &p in &points[1..] {
            if (p.x - prev_x).abs() > 1e-3 {
                drags.push(p);
                prev_x = p.x;
            }
        }
        if drags.is_empty() {
            drags.push(tail);
        }
        return drags;
    }

    let step = step_secs.clamp(MIN_SLIDE_SAMPLE_MS as f64 / 1000., MAX_SLIDE_SAMPLE_MS as f64 / 1000.);
    let count = ((total_dt / step).ceil() as usize).clamp(1, MAX_DRAGS_PER_SLIDE);
    let mut drags = Vec::with_capacity(count + points.len());
    for k in 1..=count {
        if k == count {
            drags.push(tail);
        } else {
            let time = head.time + total_dt * (k as f64 / count as f64);
            let (x, w) = eval_polyline(points, time);
            drags.push(SlidePoint { time, x, w });
        }
    }

    // Preserve sharp interior corners (e.g. zig-zags) that fall between uniform samples.
    const CORNER_DEVIATION_THRESHOLD: f64 = 10.0;
    const CORNER_SNAP_SECS: f64 = 0.004;
    let mut extra = Vec::new();
    for &vertex in &points[1..points.len() - 1] {
        if vertex.time <= head.time + 1e-4 || vertex.time >= tail.time - 1e-4 {
            continue;
        }
        let pos = drags.partition_point(|p| p.time < vertex.time);
        let left = if pos == 0 { head } else { drags[pos - 1] };
        let right = drags.get(pos).copied().unwrap_or(tail);
        let interp_x = if right.time - left.time > 1e-12 {
            left.x + (right.x - left.x) * ((vertex.time - left.time) / (right.time - left.time)).clamp(0., 1.)
        } else {
            left.x
        };
        if (vertex.x - interp_x).abs() > CORNER_DEVIATION_THRESHOLD {
            let snap_left = pos > 0 && (vertex.time - drags[pos - 1].time).abs() <= CORNER_SNAP_SECS;
            let snap_right = pos + 1 < drags.len() && (drags[pos].time - vertex.time).abs() <= CORNER_SNAP_SECS;
            if snap_left {
                drags[pos - 1] = vertex;
            } else if snap_right {
                drags[pos] = vertex;
            } else {
                extra.push(vertex);
            }
        }
    }
    if !extra.is_empty() {
        drags.extend(extra);
        drags.sort_by(|a, b| a.time.total_cmp(&b.time));
    }

    // Subdivide rapid horizontal sweeps so adjacent Drags stay comfortably reachable.
    const MAX_HORIZONTAL_STEP: f64 = 32.0;
    const TARGET_HORIZONTAL_STEP: f64 = 28.0;
    const MIN_SUBDIV_DT: f64 = 0.015;
    let mut subdivided = Vec::new();
    let mut prev = head;
    for &curr in &drags {
        let dx = (curr.x - prev.x).abs();
        let dt = curr.time - prev.time;
        if dx > MAX_HORIZONTAL_STEP && dt > 0.02 {
            let max_by_time = (dt / MIN_SUBDIV_DT).floor().max(1.0) as usize;
            let sub = ((dx / TARGET_HORIZONTAL_STEP).ceil() as usize).min(max_by_time).min(64);
            for j in 1..sub {
                let time = prev.time + dt * (j as f64 / sub as f64);
                let (x, w) = eval_polyline(points, time);
                subdivided.push(SlidePoint { time, x, w });
            }
        }
        prev = curr;
    }
    if !subdivided.is_empty() {
        drags.extend(subdivided);
        drags.sort_by(|a, b| a.time.total_cmp(&b.time));
    }

    // Deduplicate near-identical points while preserving the exact tail.
    let mut out: Vec<SlidePoint> = Vec::with_capacity(drags.len());
    for point in drags {
        if (point.time - head.time).abs() < 1e-4 && (point.x - head.x).abs() < 1e-3 {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if (point.time - last.time).abs() < 1e-4 && (point.x - last.x).abs() < 1e-3 {
                *last = point;
                continue;
            }
        }
        out.push(point);
    }
    if out.len() > MAX_DRAGS_PER_SLIDE {
        let keep_tail = tail;
        out.truncate(MAX_DRAGS_PER_SLIDE - 1);
        out.push(keep_tail);
    }
    if out.is_empty() {
        out.push(tail);
    }
    out
}

fn rpe_time(seconds: f64) -> [i32; 3] {
    // With 60 BPM one beat is one second. Euclidean division also encodes pre-roll notes.
    const RESOLUTION: i64 = 1_000_000;
    let time = (seconds * RESOLUTION as f64).round() as i64;
    [time.div_euclid(RESOLUTION) as i32, time.rem_euclid(RESOLUTION) as i32, RESOLUTION as i32]
}

fn slide_x_to_rpe(x: f64, playfield_width: f32) -> f32 {
    (((x - MALODY_SLIDE_CENTER) / MALODY_SLIDE_CENTER) as f32) * (playfield_width / 2.)
}

fn slide_size_and_area(w: f64, playfield_width: f32) -> (f32, f32) {
    let size = ((w / DEFAULT_SLIDE_WIDTH) as f32 * (playfield_width / DEFAULT_SLIDE_PLAYFIELD_WIDTH)).clamp(0.35, 3.0);
    let judge_area = size.clamp(0.5, 2.5);
    (size, judge_area)
}

fn rpe_chart(info: &ChartInfo, notes: &[LaneNote], layout: &Layout) -> Value {
    let start = notes.first().unwrap().start.min(0.).floor() - 10.;
    let end = notes.iter().map(|note| note.end.unwrap_or(note.start)).fold(0., f64::max).ceil() + 1.;
    let event = |value| {
        json!({
            "startTime": rpe_time(start), "endTime": rpe_time(end), "start": value, "end": value
        })
    };
    let notes: Vec<_> = notes
        .iter()
        .map(|note| {
            let lane = note.lane;
            let x = layout.positions[lane];
            let left = lane.checked_sub(1).map_or(f32::INFINITY, |i| x - layout.positions[i]);
            let right = layout.positions.get(lane + 1).map_or(f32::INFINITY, |next| next - x);
            let judge_area = (left.min(right) / (1350. * X_DIFF_MAX as f32)).clamp(0.01, 1.);
            json!({
                "type": if note.end.is_some() { 2 } else { 1 },
                "startTime": rpe_time(note.start), "endTime": rpe_time(note.end.unwrap_or(note.start)),
                "positionX": x, "above": 1, "yOffset": 0, "alpha": 255,
                "size": 1, "speed": 1, "isFake": 0, "visibleTime": 9999, "judgeArea": judge_area
            })
        })
        .collect();
    json!({
        "META": {
            "RPEVersion": 150, "offset": 0, "name": info.name, "composer": info.composer,
            "charter": info.charter, "level": info.level, "song": info.music, "background": info.illustration
        },
        "BPMList": [{"startTime": [0, 0, 1], "bpm": 60}],
        "judgeLineList": [{
            "Name": "Lane playfield", "Texture": "line.png", "isCover": 1,
            "eventLayers": [{
                "moveYEvents": [event(layout.line_y)], "alphaEvents": [event(255.)],
                "speedEvents": [event(layout.speed)]
            }],
            "notes": notes
        }]
    })
}

fn rpe_slide_chart(info: &ChartInfo, notes: &[SlideNote], layout: &Layout) -> Value {
    let playfield_width = if Layout::validate_playfield_width(layout.playfield_width) {
        layout.playfield_width
    } else {
        DEFAULT_SLIDE_PLAYFIELD_WIDTH
    };
    let step_secs = (if Layout::validate_sample_ms(layout.sample_ms) {
        layout.sample_ms
    } else {
        DEFAULT_SLIDE_SAMPLE_MS
    }) as f64
        / 1000.;

    struct EmittedNote {
        kind: u8,
        start: f64,
        end: f64,
        x: f32,
        size: f32,
        judge_area: f32,
    }

    let mut emitted = Vec::with_capacity(notes.len());
    for note in notes {
        let x = slide_x_to_rpe(note.x, playfield_width);
        let (size, judge_area) = slide_size_and_area(note.w, playfield_width);
        match &note.kind {
            SlideNoteKind::Tap => emitted.push(EmittedNote {
                kind: 1,
                start: note.start,
                end: note.start,
                x,
                size,
                judge_area,
            }),
            SlideNoteKind::Drag => emitted.push(EmittedNote {
                kind: 4,
                start: note.start,
                end: note.start,
                x,
                size,
                judge_area,
            }),
            SlideNoteKind::Flick => emitted.push(EmittedNote {
                kind: 3,
                start: note.start,
                end: note.start,
                x,
                size,
                judge_area,
            }),
            SlideNoteKind::StraightHold { end } => emitted.push(EmittedNote {
                kind: 2,
                start: note.start,
                end: *end,
                x,
                size,
                judge_area,
            }),
            SlideNoteKind::SlantedHold { points } => {
                // Tap head
                let head = points[0];
                let head_x = slide_x_to_rpe(head.x, playfield_width);
                let (head_size, head_area) = slide_size_and_area(head.w, playfield_width);
                emitted.push(EmittedNote {
                    kind: 1,
                    start: head.time,
                    end: head.time,
                    x: head_x,
                    size: head_size,
                    judge_area: head_area,
                });
                // Discretely sampled Drag chain
                for sample in sample_slanted_hold(points, step_secs) {
                    let sx = slide_x_to_rpe(sample.x, playfield_width);
                    let (ssize, sarea) = slide_size_and_area(sample.w, playfield_width);
                    emitted.push(EmittedNote {
                        kind: 4,
                        start: sample.time,
                        end: sample.time,
                        x: sx,
                        size: ssize,
                        judge_area: sarea,
                    });
                }
            }
        }
    }
    emitted.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.x.total_cmp(&b.x)));

    let start = emitted.first().map_or(0., |n| n.start).min(0.).floor() - 10.;
    let end = emitted.iter().map(|n| n.end).fold(0., f64::max).ceil() + 1.;
    let event = |value| {
        json!({
            "startTime": rpe_time(start), "endTime": rpe_time(end), "start": value, "end": value
        })
    };
    let rpe_notes: Vec<_> = emitted
        .into_iter()
        .map(|note| {
            json!({
                "type": note.kind,
                "startTime": rpe_time(note.start), "endTime": rpe_time(note.end),
                "positionX": note.x, "above": 1, "yOffset": 0, "alpha": 255,
                "size": note.size, "speed": 1, "isFake": 0, "visibleTime": 9999, "judgeArea": note.judge_area
            })
        })
        .collect();
    json!({
        "META": {
            "RPEVersion": 150, "offset": 0, "name": info.name, "composer": info.composer,
            "charter": info.charter, "level": info.level, "song": info.music, "background": info.illustration
        },
        "BPMList": [{"startTime": [0, 0, 1], "bpm": 60}],
        "judgeLineList": [{
            "Name": "Malody Slide playfield", "Texture": "line.png", "isCover": 1,
            "eventLayers": [{
                "moveYEvents": [event(layout.line_y)], "alphaEvents": [event(255.)],
                "speedEvents": [event(layout.speed)]
            }],
            "notes": rpe_notes
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use prpr::{core::NoteKind, fs, scene::GameScene};

    const OSU: &str = "\
osu file format v14
[General]
AudioFilename: demo.ogg
Mode: 3
[Metadata]
Title: Example
Version: 4K
[Difficulty]
CircleSize: 4
[HitObjects]
511,192,-25,1,0
0,192,500,128,0,1250:0:0:0:0:
";

    const MALODY: &str = r#"{
        "meta": {"mode":0,"mode_ext":{"column":6},"song":{"title":"Example"},"version":"6K"},
        "time": [{"beat":[0,0,1],"bpm":120},{"beat":[4,0,1],"bpm":60}],
        "note": [
            {"beat":[1,0,1],"type":1,"sound":"demo.ogg","offset":31},
            {"beat":[2,1,2],"column":3,"endbeat":[5,0,1]},
            {"beat":[4,1,2],"column":0}
        ]
    }"#;

    const MALODY_SLIDE: &str = r#"{
        "meta": {
            "mode": 7,
            "creator": "SlideMapper",
            "version": "Slide Master",
            "preview": 12000,
            "song": {"title": "SlideSong", "artist": "SlideArtist"}
        },
        "time": [
            {"beat": [0, 0, 1], "bpm": 120.0},
            {"beat": [8, 0, 1], "bpm": 240.0}
        ],
        "note": [
            {"beat": [0, 0, 1], "type": 1, "sound": "demo.ogg", "offset": 50},
            {"beat": [1, 0, 1], "x": 32, "w": 64},
            {"beat": [2, 0, 1], "x": 128, "w": 64, "type": 4},
            {"beat": [3, 0, 1], "x": 224, "w": 64, "seg": [{"beat": [1, 0, 1], "x": 0}]},
            {"beat": [5, 0, 1], "x": 64, "w": 64, "seg": [{"beat": [1, 0, 1], "x": 128}]},
            {"beat": [7, 0, 1], "x": 32, "w": 64, "seg": [
                {"beat": [1, 0, 1], "x": 192},
                {"beat": [2, 0, 1], "x": 0}
            ]}
        ]
    }"#;

    fn read_test_archive() -> LanePackage {
        let mut zip = ZipWriter::new(tempfile::tempfile().unwrap());
        let options = SimpleFileOptions::default();
        for (name, data) in [("folder/demo.osu", OSU), ("folder/demo.mc", MALODY), ("folder/DEMO.ogg", "audio")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        let file = zip.finish().unwrap();
        LanePackage::read(ZipArchive::new(BufReader::new(file)).unwrap()).unwrap()
    }

    fn read_slide_archive(mc: &str) -> LanePackage {
        let mut zip = ZipWriter::new(tempfile::tempfile().unwrap());
        let options = SimpleFileOptions::default();
        for (name, data) in [("0/slide.mc", mc), ("0/demo.ogg", "audio")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        let file = zip.finish().unwrap();
        LanePackage::read(ZipArchive::new(BufReader::new(file)).unwrap()).unwrap()
    }

    async fn verify_difficulty(package: LanePackage, index: usize, layout: Layout, decode_media: bool) {
        let ChartContent::Lanes { notes, .. } = &package.difficulties[index].content else {
            panic!("expected lane difficulty");
        };
        let expected = notes
            .iter()
            .map(|n| (n.start, n.end, layout.positions[n.lane]))
            .collect::<Vec<_>>();
        let expected_y = layout.line_y / 450.;
        let output = package.convert(index, layout).unwrap();
        let stage = tempfile::tempdir().unwrap();
        crate::scene::import_chart_to(stage.path(), "custom/lane-test".into(), output)
            .await
            .unwrap();
        let mut fs = fs::fs_from_file(stage.path()).unwrap();
        let info = fs::load_info(fs.as_mut()).await.unwrap();
        let (chart, _, format) = GameScene::load_chart_for_analysis(fs.as_mut(), &info).await.unwrap();
        assert_eq!(format, ChartFormat::Rpe);
        let mut line = chart.lines.into_iter().next().unwrap();
        line.object.set_time(0.);
        assert!((line.object.translation.1.now() - expected_y).abs() < 1e-5);
        assert_eq!(line.notes.len(), expected.len());
        let mut actual = line
            .notes
            .iter()
            .map(|note| {
                let end = match note.kind {
                    NoteKind::Hold { end_time, .. } => Some(end_time),
                    NoteKind::Click => None,
                    _ => panic!("unexpected note type"),
                };
                (note.time, end, note.object.translation.0.now() * 675.)
            })
            .collect::<Vec<_>>();
        let order = |a: &(f64, Option<f64>, f32), b: &(f64, Option<f64>, f32)| rpe_time(a.0).cmp(&rpe_time(b.0)).then_with(|| a.2.total_cmp(&b.2));
        actual.sort_by(order);
        let mut expected = expected;
        expected.sort_by(order);
        for ((actual_start, actual_end, actual_x), (start, end, x)) in actual.into_iter().zip(expected) {
            assert!((actual_start - start).abs() < 1e-6);
            assert!((actual_x - x).abs() < 1e-4);
            assert_eq!(actual_end.is_some(), end.is_some());
            if let (Some(actual_end), Some(end)) = (actual_end, end) {
                assert!((actual_end - end).abs() < 1e-6);
            }
        }
        if decode_media {
            sasa::AudioClip::new(fs.load_file(&info.music).await.unwrap()).unwrap();
        }
        image::load_from_memory(&fs.load_file(&info.illustration).await.unwrap()).unwrap();
    }

    #[tokio::test]
    async fn lane_archives_round_trip_through_normal_chart_import() {
        let osu = read_test_archive();
        assert_eq!(osu.difficulties.len(), 2);
        let ChartContent::Lanes { notes: osu_notes, .. } = &osu.difficulties[0].content else {
            panic!("expected osu lanes");
        };
        assert_eq!(osu_notes[0].lane, 3);
        assert_eq!(osu_notes[0].start, -0.025);
        let malody = read_test_archive();
        let ChartContent::Lanes { notes: malody_notes, .. } = &malody.difficulties[1].content else {
            panic!("expected malody lanes");
        };
        let hold = &malody_notes[0];
        assert!((hold.start - 0.719).abs() < 1e-9);
        assert!((hold.end.unwrap() - 2.469).abs() < 1e-9);
        verify_difficulty(
            osu,
            0,
            Layout {
                positions: vec![-500., -175., 90., 410.],
                playfield_width: DEFAULT_SLIDE_PLAYFIELD_WIDTH,
                sample_ms: DEFAULT_SLIDE_SAMPLE_MS,
                line_y: -250.,
                speed: 8.,
            },
            false,
        )
        .await;
        verify_difficulty(
            malody,
            1,
            Layout {
                positions: Layout::evenly_spaced(6, 200.),
                playfield_width: DEFAULT_SLIDE_PLAYFIELD_WIDTH,
                sample_ms: DEFAULT_SLIDE_SAMPLE_MS,
                line_y: -300.,
                speed: 12.,
            },
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn malody_slide_round_trips_all_note_types_through_normal_chart_import() {
        let package = read_slide_archive(MALODY_SLIDE);
        assert_eq!(package.difficulties.len(), 1);
        assert!(package.difficulties[0].is_slide());
        assert_eq!(package.difficulties[0].info.name, "SlideSong");
        assert_eq!(package.difficulties[0].info.composer, "SlideArtist");
        assert_eq!(package.difficulties[0].info.charter, "SlideMapper");
        assert_eq!(package.difficulties[0].info.level, "Slide Master");

        let layout = Layout::default_for(&package.difficulties[0]);
        let output = package.convert(0, layout).unwrap();
        let stage = tempfile::tempdir().unwrap();
        crate::scene::import_chart_to(stage.path(), "custom/malody-slide-test".into(), output)
            .await
            .unwrap();

        let mut fs = fs::fs_from_file(stage.path()).unwrap();
        let info = fs::load_info(fs.as_mut()).await.unwrap();
        let (chart, _, format) = GameScene::load_chart_for_analysis(fs.as_mut(), &info).await.unwrap();
        assert_eq!(format, ChartFormat::Rpe);
        let line = &chart.lines[0];

        // audio_time = 0.05s; beat 0..8 is 120 BPM (0.5s/beat), beat 8+ is 240 BPM (0.25s/beat).
        // 1) Blue tap at beat 1 (t=0.45), x=32 -> RPE -450
        let tap = line
            .notes
            .iter()
            .find(|n| matches!(n.kind, NoteKind::Click) && (n.time - 0.45).abs() < 1e-5)
            .expect("missing converted blue tap");
        assert!((tap.object.translation.0.now() * 675. - (-450.)).abs() < 1e-3);

        // 2) Yellow note (type=4) at beat 2 (t=0.95), x=128 -> RPE 0, NoteKind::Drag
        let yellow = line
            .notes
            .iter()
            .find(|n| matches!(n.kind, NoteKind::Drag) && (n.time - 0.95).abs() < 1e-5)
            .expect("missing converted yellow drag");
        assert!((yellow.object.translation.0.now() * 675. - 0.).abs() < 1e-3);

        // 3) Straight hold at beat 3..4 (t=1.45..1.95), x=224 -> RPE +450, NoteKind::Hold
        let holds: Vec<_> = line
            .notes
            .iter()
            .filter(|n| matches!(n.kind, NoteKind::Hold { .. }))
            .collect();
        assert_eq!(holds.len(), 1, "only straight holds should convert to Phira Hold");
        let NoteKind::Hold { end_time, .. } = holds[0].kind else { unreachable!() };
        assert!((holds[0].time - 1.45).abs() < 1e-5);
        assert!((end_time - 1.95).abs() < 1e-5);
        assert!((holds[0].object.translation.0.now() * 675. - 450.).abs() < 1e-3);

        // 4) Slanted hold 1: beat 5..6 (t=2.45..2.95), x: 64 (-300) -> 192 (+300)
        // Must have Tap head at t=2.45, x=-300 and a Drag chain reaching t=2.95, x=+300.
        let s1_head = line
            .notes
            .iter()
            .find(|n| matches!(n.kind, NoteKind::Click) && (n.time - 2.45).abs() < 1e-5)
            .expect("missing Tap head for slanted hold 1");
        assert!((s1_head.object.translation.0.now() * 675. - (-300.)).abs() < 1e-3);
        let s1_drags: Vec<_> = line
            .notes
            .iter()
            .filter(|n| matches!(n.kind, NoteKind::Drag) && n.time > 2.45 + 1e-4 && n.time <= 2.95 + 1e-4)
            .collect();
        assert!(s1_drags.len() >= 8, "expected dense Drag chain for 0.5s slanted hold, got {}", s1_drags.len());
        for drag in &s1_drags {
            let u = (drag.time - 2.45) / 0.5;
            let expected_x = -300. + 600. * u as f32;
            let actual_x = drag.object.translation.0.now() * 675.;
            assert!((actual_x - expected_x).abs() < 1e-2, "at t={}, got x={}, expected {}", drag.time, actual_x, expected_x);
        }
        let s1_tail = s1_drags.last().unwrap();
        assert!((s1_tail.time - 2.95).abs() < 1e-5);
        assert!((s1_tail.object.translation.0.now() * 675. - 300.).abs() < 1e-3);

        // 5) Multi-segment zig-zag slanted hold across BPM change (beat 7->8 at 120 BPM = 0.5s, beat 8->9 at 240 BPM = 0.25s)
        // Head: beat 7 (t=3.45, x=32 -> -450), Corner: beat 8 (t=3.95, x=224 -> +450), Tail: beat 9 (t=4.20, x=32 -> -450)
        let s2_head = line
            .notes
            .iter()
            .find(|n| matches!(n.kind, NoteKind::Click) && (n.time - 3.45).abs() < 1e-5)
            .expect("missing Tap head for zig-zag slanted hold");
        assert!((s2_head.object.translation.0.now() * 675. - (-450.)).abs() < 1e-3);
        let s2_drags: Vec<_> = line
            .notes
            .iter()
            .filter(|n| matches!(n.kind, NoteKind::Drag) && n.time > 3.45 + 1e-4 && n.time <= 4.20 + 1e-4)
            .collect();
        assert!(s2_drags.len() >= 12);
        let corner = s2_drags
            .iter()
            .min_by(|a, b| (a.time - 3.95).abs().total_cmp(&(b.time - 3.95).abs()))
            .unwrap();
        assert!((corner.time - 3.95).abs() < 0.01);
        assert!((corner.object.translation.0.now() * 675. - 450.).abs() < 5., "corner peak should reach +450");
        let s2_tail = s2_drags.last().unwrap();
        assert!((s2_tail.time - 4.20).abs() < 1e-5);
        assert!((s2_tail.object.translation.0.now() * 675. - (-450.)).abs() < 1e-3);
    }

    #[test]
    fn malody_slide_edge_cases_and_mixed_archive() {
        let mc = r#"{
            "meta": {"mode": 7, "audio": "demo.ogg", "offset": 0, "song": {"title": "Edge"}, "version": "Hard"},
            "time": [{"beat": [0, 0, 1], "bpm": 120}],
            "note": [
                {"beat": [1, 0, 1], "x": 64, "w": 64, "seg": [{"beat": [0, 1, 2], "x": 0}, {"beat": [1, 0, 1], "x": 0}]},
                {"beat": [3, 0, 1], "x": 192, "endbeat": [4, 0, 1]},
                {"beat": [5, 0, 1], "x": 128, "dir": 4},
                {"beat": [6, 0, 1], "x": 0, "w": 128, "seg": [{"beat": [0, 1, 8], "x": 256}]},
                {"beat": [7, 0, 1], "x": 32, "seg": [{"beat": [0, 1, 16], "x": 192}, {"beat": [0, 1, 8], "x": 0}]},
                {"beat": [8, 0, 1], "x": 100, "seg": [{"beat": [0, 0, 1], "x": 0}]},
                {"beat": [9, 0, 1], "x": 0}
            ]
        }"#;
        let diff = parse_malody(mc).unwrap().unwrap();
        let ChartContent::Slide { notes } = &diff.content else {
            panic!("expected slide content");
        };
        assert_eq!(diff.audio, "demo.ogg");
        assert!(matches!(notes[0].kind, SlideNoteKind::StraightHold { end } if (end - 1.0).abs() < 1e-9));
        assert!(matches!(notes[1].kind, SlideNoteKind::StraightHold { end } if (end - 2.0).abs() < 1e-9));
        assert!(matches!(notes[2].kind, SlideNoteKind::Flick));
        assert!(matches!(notes[3].kind, SlideNoteKind::SlantedHold { .. }));
        assert!(matches!(notes[4].kind, SlideNoteKind::SlantedHold { .. }));
        assert!(matches!(notes[5].kind, SlideNoteKind::Tap), "zero-duration straight seg becomes Tap");
        assert!(matches!(notes[6].kind, SlideNoteKind::Tap));

        if let SlideNoteKind::SlantedHold { points } = &notes[3].kind {
            let drags = sample_slanted_hold(points, 0.0625);
            assert!(drags.len() >= 3, "fast full-width sweep should subdivide, got {}", drags.len());
            assert!((drags.last().unwrap().x - 256.).abs() < 1e-6);
        }
        if let SlideNoteKind::SlantedHold { points } = &notes[4].kind {
            let drags = sample_slanted_hold(points, 0.2);
            assert!(drags.iter().any(|p| (p.x - 224.).abs() < 1e-3), "zig-zag peak must be preserved");
            assert!((drags.last().unwrap().x - 32.).abs() < 1e-3);
        }

        let mut zip = ZipWriter::new(tempfile::tempfile().unwrap());
        let options = SimpleFileOptions::default();
        for (name, data) in [("0/key.mc", MALODY), ("0/slide.mc", MALODY_SLIDE), ("0/demo.ogg", "audio")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        let pkg = LanePackage::read(ZipArchive::new(BufReader::new(zip.finish().unwrap())).unwrap()).unwrap();
        assert_eq!(pkg.difficulties.len(), 2);
        assert_eq!(pkg.difficulties[0].lanes(), Some(6));
        assert!(pkg.difficulties[1].is_slide());
    }

    #[tokio::test]
    #[ignore = "requires local sample files"]
    async fn local_lane_archive_samples() {
        for variable in ["PHIRA_TEST_OSZ", "PHIRA_TEST_MCZ"] {
            let path = std::env::var_os(variable).expect("missing sample path");
            let open = || LanePackage::read(ZipArchive::new(BufReader::new(File::open(&path).unwrap())).unwrap()).unwrap();
            for index in 0..open().difficulties.len() {
                let package = open();
                let chart = &package.difficulties[index];
                if let Some(lanes) = chart.lanes() {
                    println!("{variable} difficulty {}: {}K", index + 1, lanes);
                    verify_difficulty(
                        package,
                        index,
                        Layout {
                            positions: Layout::evenly_spaced(lanes, 1200. / lanes as f32),
                            playfield_width: DEFAULT_SLIDE_PLAYFIELD_WIDTH,
                            sample_ms: DEFAULT_SLIDE_SAMPLE_MS,
                            line_y: -300.,
                            speed: 12.,
                        },
                        true,
                    )
                    .await;
                } else {
                    println!("{variable} difficulty {}: Slide", index + 1);
                    let layout = Layout::default_for(chart);
                    let output = package.convert(index, layout).unwrap();
                    let stage = tempfile::tempdir().unwrap();
                    crate::scene::import_chart_to(stage.path(), "custom/slide-sample".into(), output)
                        .await
                        .unwrap();
                    let mut fs = fs::fs_from_file(stage.path()).unwrap();
                    let info = fs::load_info(fs.as_mut()).await.unwrap();
                    let (parsed, _, format) = GameScene::load_chart_for_analysis(fs.as_mut(), &info).await.unwrap();
                    assert_eq!(format, ChartFormat::Rpe);
                    assert!(!parsed.lines[0].notes.is_empty());
                    println!("  -> converted {} RPE notes", parsed.lines[0].notes.len());
                    sasa::AudioClip::new(fs.load_file(&info.music).await.unwrap()).unwrap();
                    image::load_from_memory(&fs.load_file(&info.illustration).await.unwrap()).unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn malody_slide_custom_layout_unsorted_segs_width_interpolation_and_errors() {
        // Unsorted segs, mixed straight-then-slanted hold, width change 32 -> 128, negative pre-roll note, custom width & sample_ms.
        let mc = r#"{
            "meta": {"mode": 7, "song": {"titleorg": "原题", "title": "Fallback", "artistorg": "原作者"}, "version": "EX"},
            "time": [{"beat": [0, 0, 1], "bpm": 120}],
            "note": [
                {"beat": [1, 0, 1], "type": 1, "sound": "demo.ogg", "offset": 0},
                {"beat": [0, 1, 2], "x": 128, "w": 64},
                {"beat": [2, 0, 1], "x": 64, "w": 32, "seg": [
                    {"beat": [2, 0, 1], "x": 128, "w": 128},
                    {"beat": [1, 0, 1], "x": 0, "w": 64}
                ]},
                {"beat": [5, 0, 1], "x": 200, "type": 4, "w": 96}
            ]
        }"#;
        let pkg = read_slide_archive(mc);
        assert_eq!(pkg.difficulties[0].info.name, "原题");
        assert_eq!(pkg.difficulties[0].info.composer, "原作者");

        let custom = Layout {
            positions: Vec::new(),
            playfield_width: 800.,
            sample_ms: 100.,
            line_y: -200.,
            speed: 10.,
        };
        let output = pkg.convert(0, custom).unwrap();
        let stage = tempfile::tempdir().unwrap();
        crate::scene::import_chart_to(stage.path(), "custom/malody-slide-custom".into(), output)
            .await
            .unwrap();
        let mut fs = fs::fs_from_file(stage.path()).unwrap();
        let info = fs::load_info(fs.as_mut()).await.unwrap();
        let (chart, _, _) = GameScene::load_chart_for_analysis(fs.as_mut(), &info).await.unwrap();
        let mut line = chart.lines.into_iter().next().unwrap();
        line.object.set_time(0.);
        assert!((line.object.translation.1.now() - (-200. / 450.)).abs() < 1e-5);

        // Pre-roll blue tap at beat 0.5 (t = 0.25 - 0.50 = -0.25), x = 128 -> 0
        let preroll = line
            .notes
            .iter()
            .find(|n| matches!(n.kind, NoteKind::Click) && (n.time - (-0.25)).abs() < 1e-5)
            .expect("missing pre-roll blue tap");
        assert!((preroll.object.translation.0.now() * 675.).abs() < 1e-3);

        // Mixed straight-then-slanted hold at beat 2..4 (t = 0.5..1.5):
        // beat 2..3 (t=0.5..1.0): x stays at 64 -> (64-128)/128 * 400 = -200
        // beat 3..4 (t=1.0..1.5): x moves 64 (-200) -> 192 (+200), w grows 64 -> 128
        assert!(line.notes.iter().all(|n| !matches!(n.kind, NoteKind::Hold { .. })), "mixed straight+slanted must become Tap+Drag chain");
        let head = line
            .notes
            .iter()
            .find(|n| matches!(n.kind, NoteKind::Click) && (n.time - 0.5).abs() < 1e-5)
            .expect("missing mixed slide Tap head");
        assert!((head.object.translation.0.now() * 675. - (-200.)).abs() < 1e-3);
        let drags: Vec<_> = line
            .notes
            .iter()
            .filter(|n| matches!(n.kind, NoteKind::Drag) && n.time > 0.5 + 1e-4 && n.time <= 1.5 + 1e-4)
            .collect();
        assert!(drags.len() >= 10);
        // Midpoint at t=1.0 should still be at x=-200 (after sorting unsorted segs!)
        let mid = drags.iter().min_by(|a, b| (a.time - 1.0).abs().total_cmp(&(b.time - 1.0).abs())).unwrap();
        assert!((mid.object.translation.0.now() * 675. - (-200.)).abs() < 5.);
        let tail = drags.last().unwrap();
        assert!((tail.time - 1.5).abs() < 1e-5);
        assert!((tail.object.translation.0.now() * 675. - 200.).abs() < 1e-3);
        // Scale grew along width interpolation (w=32 -> w=128)
        assert!(tail.object.scale.0.now() > head.object.scale.0.now() * 2.);

        // Yellow note at beat 5 (t = 2.0), x = 200 -> (200-128)/128 * 400 = +225
        let yellow = line
            .notes
            .iter()
            .find(|n| matches!(n.kind, NoteKind::Drag) && (n.time - 2.0).abs() < 1e-5)
            .expect("missing yellow drag");
        assert!((yellow.object.translation.0.now() * 675. - 225.).abs() < 1e-3);

        // Error & ignored-mode checks
        let catch_mode = r#"{"meta":{"mode":3},"time":[{"beat":[0,0,1],"bpm":120}],"note":[{"beat":[0,0,1],"x":128}]}"#;
        assert!(parse_malody(catch_mode).unwrap().is_none(), "unsupported mode 3 should return Ok(None)");

        let neg_seg = r#"{"meta":{"mode":7,"audio":"a.ogg"},"time":[{"beat":[0,0,1],"bpm":120}],"note":[{"beat":[1,0,1],"x":64,"seg":[{"beat":[-1,0,1],"x":10}]}]}"#;
        assert!(parse_malody(neg_seg).is_err(), "negative seg beat must be rejected");

        let zero_den = r#"{"meta":{"mode":7,"audio":"a.ogg"},"time":[{"beat":[0,0,0],"bpm":120}],"note":[{"beat":[1,0,1],"x":64}]}"#;
        assert!(parse_malody(zero_den).is_err(), "zero beat denominator must be rejected");

        let empty_notes = r#"{"meta":{"mode":7,"audio":"a.ogg"},"time":[{"beat":[0,0,1],"bpm":120}],"note":[{"beat":[0,0,1],"type":1,"sound":"a.ogg"}]}"#;
        assert!(parse_malody(empty_notes).is_err(), "slide chart with only sound note must fail");
    }

    #[test]
    fn import_dialog_switches_between_key_and_slide_fields() {
        let mut zip = ZipWriter::new(tempfile::tempfile().unwrap());
        let options = SimpleFileOptions::default();
        for (name, data) in [("0/key.mc", MALODY), ("0/slide.mc", MALODY_SLIDE), ("0/demo.ogg", "audio")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        let pkg = LanePackage::read(ZipArchive::new(BufReader::new(zip.finish().unwrap())).unwrap()).unwrap();
        let mut dlg = ImportDialog::new(pkg);
        // Starts on 6K Key
        assert!(!dlg.is_slide_selected_for_test());
        assert!(dlg.apply_field_for_test("lane-import-speed", "15"));
        assert!(dlg.apply_field_for_test("lane-import-height", "-260"));
        // Switch to Slide
        dlg.change_difficulty_for_test(1);
        assert!(dlg.is_slide_selected_for_test());
        assert_eq!(dlg.field_value_for_test("lane-import-speed"), "15");
        assert_eq!(dlg.field_value_for_test("lane-import-height"), "-260");
        assert_eq!(dlg.field_value_for_test("slide-import-width"), "1200");
        assert_eq!(dlg.field_value_for_test("slide-import-sample"), "62.5");
        assert!(dlg.apply_field_for_test("slide-import-width", "1000"));
        assert!(!dlg.apply_field_for_test("slide-import-width", "50"));
        assert!(!dlg.apply_field_for_test("slide-import-width", "2000"));
        assert!(dlg.apply_field_for_test("slide-import-sample", "40"));
        assert!(!dlg.apply_field_for_test("slide-import-sample", "2"));
        assert!(!dlg.apply_field_for_test("slide-import-sample", "900"));
        assert_eq!(dlg.field_value_for_test("slide-import-width"), "1000");
        assert_eq!(dlg.field_value_for_test("slide-import-sample"), "40");
    }

}

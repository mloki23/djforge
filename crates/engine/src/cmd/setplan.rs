//! Next-track suggestions and set planning, on djforge's own analysis: what mixforge's
//! `suggest.py` and `planner.py` do, in Rust. Assistive only: the DJ chooses and finalises by ear.
//!
//! Key moves follow Mixed In Key's harmonic mixing guide and "Beyond Beatmatching" (Vorobyev &
//! Coomes): same key, ±1 and the relative key are safe; +2 and +7 are energy boosts, mixed quickly
//! and used every 20 to 30 minutes; only two of the four diagonals are related; energy moves a
//! level at a time. Pure functions: the commands ([`super::agent`]) gather the tracks.

use serde_json::{Value, json};

/// A track as suggestions and planning see it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Tune {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub bpm: f64,
    /// Camelot (`8A`).
    pub camelot: String,
    /// 1 to 10.
    pub energy: Option<f64>,
    pub duration: Option<f64>,
    /// The tempo holds across the track.
    pub steady: bool,
}

/// A track with what planning needs of its beat grid and loudness (seconds of its file).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SetTrack {
    pub tune: Tune,
    pub first_downbeat: f64,
    pub audio_end: f64,
    pub lufs: Option<f64>,
    /// Its sections (intro, buildup, drop, groove, breakdown, outro), each its first bar from the
    /// first downbeat, in order; empty when not known.
    pub sections: Vec<(i64, String)>,
}

/// A Camelot key as (number 1–12, minor).
fn wheel(code: &str) -> Option<(i32, bool)> {
    let c = code.trim().to_ascii_uppercase();
    let minor = c.ends_with('A');
    let n: i32 = c.strip_suffix(['A', 'B'])?.parse().ok()?;
    (1..=12).contains(&n).then_some((n, minor))
}

/// The key's name for a Camelot code (`8A` → `Am`).
pub(crate) fn key_name(code: &str) -> String {
    const MINOR: [&str; 12] = ["G#m", "D#m", "A#m", "Fm", "Cm", "Gm", "Dm", "Am", "Em", "Bm", "F#m", "C#m"];
    const MAJOR: [&str; 12] = ["B", "F#", "C#", "G#", "D#", "A#", "F", "C", "G", "D", "A", "E"];
    match wheel(code) {
        Some((n, minor)) => (if minor { MINOR } else { MAJOR }).get((n - 1) as usize).map_or_else(String::new, |s| (*s).to_string()),
        None => String::new(),
    }
}

/// Energy-boost key moves.
const BOOSTS: [&str; 2] = ["+2 energy boost", "+7 semitone boost"];
const CURVEBALL: &str = "curveball - use with caution";

/// How key `b` follows key `a`, in words, and its rank: 0 safe … 4 a curveball. `None` when either
/// isn't a Camelot key.
pub(crate) fn relation(a: &str, b: &str) -> Option<(String, u8)> {
    let ((na, ma), (nb, mb)) = (wheel(a)?, wheel(b)?);
    let up = (nb - na).rem_euclid(12);
    let r = |s: &str, k| Some((s.to_string(), k));
    if ma == mb {
        return match up {
            0 => r("same key", 0),
            1 => r("+1 up", 0),
            11 => r("-1 down", 0),
            2 => r(BOOSTS[0], 1),
            7 => r(BOOSTS[1], 1),
            10 => r("-2 wind down", 2),
            4 => r("+4 (Guetta - test first)", 3),
            _ => r(CURVEBALL, 4),
        };
    }
    if up == 0 {
        let name = |n: i32, minor: bool| format!("{n}{}", if minor { 'A' } else { 'B' });
        return Some((format!("{}→{} switch", name(na, ma), name(nb, mb)), 0));
    }
    // Only B→A +1 (8B → 9A) and A→B −1 (8A → 7B) are related.
    if (!ma && mb && up == 1) || (ma && !mb && up == 11) {
        return r("diagonal (related)", 1);
    }
    r(CURVEBALL, 4)
}

/// How far tempo `b` is from `a` (percent), played at half, normal or double time to meet it.
fn tempo_off(a: f64, b: f64) -> f64 {
    [1.0, 2.0, 0.5].into_iter().map(|m| (b * m - a) / a * 100.0).min_by(|x, y| x.abs().total_cmp(&y.abs())).unwrap_or(f64::INFINITY)
}

/// Words in a title that don't tell songs apart.
const NOISE: &[&str] = &[
    "original",
    "extended",
    "radio",
    "club",
    "mix",
    "remix",
    "rmx",
    "edit",
    "version",
    "vip",
    "bootleg",
    "rework",
    "dub",
    "remaster",
    "remastered",
    "feat",
    "ft",
    "featuring",
    "vs",
    "and",
    "the",
    "a",
    "of",
    "hq",
    "vinyl",
    "rip",
    "official",
    "video",
    "audio",
    "free",
    "download",
    "dl",
];

/// The words of a title that name the song: no brackets, no artist before " - ", no mix words or years.
fn core_title(title: &str, artist: &str) -> std::collections::BTreeSet<String> {
    let mut plain = String::new();
    let mut depth = 0;
    for c in title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = i32::max(depth - 1, 0),
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    // "Artist - Title": the title side.
    let plain = plain.replace(" – ", " - ").replace(" — ", " - ");
    let side = plain.rsplit(" - ").next().unwrap_or(&plain).to_string();
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase().split(|c: char| !(c.is_alphanumeric() || c == '\'')).filter(|w| !w.is_empty()).map(str::to_string).collect()
    };
    let spell = |w: String| match w.as_str() {
        "u" => "you".to_string(),
        "2" => "to".to_string(),
        "n" => "and".to_string(),
        "4" => "for".to_string(),
        "ur" => "your".to_string(),
        "da" | "tha" => "the".to_string(),
        _ => w,
    };
    let by: std::collections::BTreeSet<String> = words(artist).into_iter().collect();
    words(&side)
        .into_iter()
        .map(spell)
        .filter(|w| !by.contains(w) && !NOISE.contains(&w.as_str()))
        .filter(|w| !(w.len() == 4 && (w.starts_with("19") || w.starts_with("20")) && w.chars().all(|c| c.is_ascii_digit())))
        .collect()
}

/// Two tracks are versions of one song (remixes, edits, bootlegs), by their titles.
pub(crate) fn same_song(a: &Tune, b: &Tune) -> bool {
    let (ta, tb) = (core_title(&a.title, &a.artist), core_title(&b.title, &b.artist));
    if ta.is_empty() || tb.is_empty() {
        return false;
    }
    let shared = ta.intersection(&tb).count();
    let all = ta.union(&tb).count();
    ta == tb || (shared >= 2 && shared as f64 / all as f64 >= 0.7)
}

/// Which way the set is going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Steady,
    Up,
    Down,
}

/// Tracks of `pool` ranked as the next one after `current`, best first, at most `limit`: tracks
/// in `in_set`, without a steady tempo, or more than 8 % off in tempo (half and double time count)
/// are left out.
pub(crate) fn suggest(current: &Tune, pool: &[Tune], in_set: &[Tune], direction: Direction, limit: usize) -> Vec<Value> {
    let used: std::collections::HashSet<String> = in_set.iter().chain(std::iter::once(current)).map(|t| super::library::path_key(&t.path)).collect();
    let mut out: Vec<(f64, Value)> = Vec::new();
    for t in pool {
        if !t.steady || used.contains(&super::library::path_key(&t.path)) {
            continue;
        }
        let Some((label, mut rank)) = relation(&current.camelot, &t.camelot) else { continue };
        let dbpm = tempo_off(current.bpm, t.bpm);
        if dbpm.is_nan() || dbpm.abs() > 8.0 {
            continue;
        }
        // 1 point per % of stretch: a 3 % stretch weighs like one step round the wheel.
        let tempo_cost = match direction {
            Direction::Steady => dbpm.abs(),
            // A gradual climb: about +2 % a track.
            Direction::Up => {
                if label == "+1 up" || BOOSTS.contains(&label.as_str()) {
                    rank = rank.saturating_sub(1);
                }
                if dbpm < -0.5 { dbpm.abs() * 2.0 } else { (dbpm - 2.0).abs() }
            }
            Direction::Down => {
                if label == "-1 down" || label == "-2 wind down" {
                    rank = rank.saturating_sub(1);
                }
                if dbpm > 0.5 { dbpm.abs() * 2.0 } else { (dbpm + 2.0).abs() }
            }
        };
        let same = in_set.iter().chain(std::iter::once(current)).find(|s| same_song(s, t)).map(|s| s.title.clone());
        // Energy (1-10): steady keeps it, up wants +1, down −1; a jump of 2 or more is too abrupt.
        let de = match (t.energy, current.energy) {
            (Some(a), Some(b)) => Some(a - b),
            _ => None,
        };
        let want = match direction {
            Direction::Steady => 0.0,
            Direction::Up => 1.0,
            Direction::Down => -1.0,
        };
        let energy_cost = de.map_or(0.0, |d| (d - want).abs() * 1.5 + if d.abs() >= 2.0 { 4.0 } else { 0.0 });
        let score = f64::from(rank) * 3.0 + tempo_cost + energy_cost + if same.is_some() { 20.0 } else { 0.0 };
        let score = (score * 100.0).round() / 100.0;
        out.push((
            score,
            json!({"path": t.path, "title": t.title, "artist": t.artist, "bpm": t.bpm, "camelot": t.camelot, "key": key_name(&t.camelot),
                "relation": label, "rank": rank, "bpm_delta_pct": (dbpm * 10.0).round() / 10.0, "duration": t.duration,
                "same_song_as": same, "score": score, "energy": t.energy, "energy_delta": de}),
        ));
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out.into_iter().take(limit).map(|(_, v)| v).collect()
}

// ---- Set planning ----

/// Bars of a phrase.
const PHRASE_BARS: i64 = 16;
/// The biggest tempo change a transition glides through (a fraction); bigger ones echo out.
const MAX_RAMP: f64 = 0.06;
/// The loudness every track is brought to (LUFS).
const TARGET_LUFS: f64 = -10.0;
/// A track's length when it isn't known (s), for the journey's timing.
const GUESS_S: f64 = 360.0;

/// A transition style: its default bars and whether the tempo glides through it.
fn style_of(name: &str) -> (i64, bool) {
    match name {
        "quick" => (8, true),
        "long" => (32, true),
        "echo" => (2, false),
        _ => (16, true), // blend, filter
    }
}

/// The order tracks are played in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Order {
    Keep,
    Harmonic,
    Rising,
}

/// What the planner is asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlanAsk {
    pub order: Order,
    /// One master tempo (every track stretched to it), else each at its own, gliding.
    pub master_bpm: Option<f64>,
    pub master: bool,
    pub bars: Option<i64>,
    /// `auto` or a style for every transition.
    pub style: String,
    pub minutes_per_track: Option<f64>,
    pub keep_variable: bool,
}

/// 0 the same key, 1 a neighbour or the relative, more a clash.
fn camelot_distance(a: &str, b: &str) -> f64 {
    match (wheel(a), wheel(b)) {
        (Some((na, ma)), Some((nb, mb))) => {
            let d = (na - nb).rem_euclid(12);
            let step = f64::from(d.min(12 - d));
            if ma == mb { step } else { 1.0 + step }
        }
        _ => 6.0,
    }
}

fn step_cost(a: &Tune, b: &Tune) -> f64 {
    camelot_distance(&a.camelot, &b.camelot) + (a.bpm - b.bpm).abs() * 0.35
}

/// The cheapest greedy path through key and tempo, tried from every start.
fn harmonic_order(tracks: Vec<SetTrack>) -> Vec<SetTrack> {
    let n = tracks.len();
    let mut best: Option<(f64, Vec<usize>)> = None;
    for start in 0..n {
        let mut left: Vec<usize> = (0..n).filter(|&i| i != start).collect();
        let mut path = vec![start];
        let mut cost = 0.0;
        while !left.is_empty() {
            let last = &tracks[*path.last().unwrap_or(&start)].tune;
            let (k, c) =
                left.iter().enumerate().map(|(k, &i)| (k, step_cost(last, &tracks[i].tune))).min_by(|x, y| x.1.total_cmp(&y.1)).unwrap_or((0, 0.0));
            cost += c;
            path.push(left.remove(k));
        }
        if best.as_ref().is_none_or(|b| cost < b.0) {
            best = Some((cost, path));
        }
    }
    let order = best.map(|b| b.1).unwrap_or_default();
    let mut slots: Vec<Option<SetTrack>> = tracks.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots.get_mut(i).and_then(Option::take)).collect()
}

/// A journey: the tempo climbs. At each step the candidates are the tracks within 2 bpm of the
/// slowest left; the most key-compatible (then the closest tempo) comes next.
fn rising_order(mut left: Vec<SetTrack>) -> Vec<SetTrack> {
    left.sort_by(|a, b| a.tune.bpm.total_cmp(&b.tune.bpm));
    let mut order = Vec::with_capacity(left.len());
    if left.is_empty() {
        return order;
    }
    order.push(left.remove(0));
    while let Some(slowest) = left.first().map(|t| t.tune.bpm) {
        let cur = order.last().map(|t: &SetTrack| t.tune.clone());
        let Some(cur) = cur else { break };
        let k = left
            .iter()
            .enumerate()
            .filter(|(_, t)| t.tune.bpm <= slowest + 2.0)
            .min_by(|(_, a), (_, b)| {
                let ka = (camelot_distance(&cur.camelot, &a.tune.camelot), (a.tune.bpm - cur.bpm).abs());
                let kb = (camelot_distance(&cur.camelot, &b.tune.camelot), (b.tune.bpm - cur.bpm).abs());
                ka.0.total_cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
            })
            .map_or(0, |(k, _)| k);
        order.push(left.remove(k));
    }
    order
}

/// Plays a half- or double-time track against `master` (70 bpm in a 140 set).
fn tempo_multiplier(bpm: f64, master: f64) -> f64 {
    [0.5, 1.0, 2.0].into_iter().min_by(|a, b| (bpm * a - master).abs().total_cmp(&(bpm * b - master).abs())).unwrap_or(1.0)
}

/// A style for `a` → `b`, and why.
fn choose_style(a: &Tune, b: &Tune, play_a: f64, play_b: f64) -> (&'static str, String) {
    let jump = (play_b / play_a - 1.0).abs();
    if jump > MAX_RAMP {
        return ("echo", format!("tempo jump {:.0}% is too big to ramp smoothly", 100.0 * jump));
    }
    let (label, rank) = relation(&a.camelot, &b.camelot).unwrap_or_else(|| (CURVEBALL.to_string(), 4));
    let moved = format!("{} -> {}", a.camelot, b.camelot);
    if rank >= 4 {
        return ("quick", format!("curveball key move ({moved}): keep the overlap short"));
    }
    if BOOSTS.contains(&label.as_str()) {
        return ("quick", format!("{label} ({moved}): mix a boost quickly, the melodies clash"));
    }
    if rank >= 1 {
        return ("blend", format!("{label} ({moved}), beat-matched blend"));
    }
    ("blend", "beat-matched blend with bass swap".to_string())
}

/// Mixed In Key's energy guidance on an order: a level at a time (2 or more is too abrupt), and
/// energy boosts only every 20 to 30 minutes.
fn journey_notes(tracks: &[SetTrack]) -> Vec<String> {
    let mut notes = Vec::new();
    let (mut minutes, mut last_boost): (f64, Option<f64>) = (0.0, None);
    for w in tracks.windows(2) {
        let [a, b] = w else { continue };
        let (a, b) = (&a.tune, &b.tune);
        minutes += a.duration.unwrap_or(GUESS_S) / 60.0 * 0.75;
        if let (Some(ea), Some(eb)) = (a.energy, b.energy)
            && (eb - ea).abs() >= 2.0
        {
            notes.push(format!(
                "Energy jumps {ea} -> {eb} into {}: Mixed In Key advises one level at a time (fine as a deliberate breather or a drop back in).",
                b.title
            ));
        }
        if let Some((label, _)) = relation(&a.camelot, &b.camelot)
            && BOOSTS.contains(&label.as_str())
        {
            if let Some(last) = last_boost
                && minutes - last < 20.0
            {
                notes.push(format!(
                    "{label} into {} only ~{:.0} min after the last boost: use boosts sparingly (about every 20-30 min).",
                    b.title,
                    minutes - last
                ));
            }
            last_boost = Some(minutes);
        }
    }
    notes
}

/// The labels of `t`'s sections that bars `first .. first + length` overlap.
fn labels_in(t: &SetTrack, first: i64, length: i64) -> Vec<&str> {
    let s = &t.sections;
    s.iter()
        .enumerate()
        .filter(|(k, (start, _))| {
            let end = s.get(k + 1).map_or(i64::MAX, |n| n.0);
            *start < first + length && end > first
        })
        .map(|(_, (_, l))| l.as_str())
        .collect()
}

/// Bars `b .. b + n` of `t` overlap a breakdown.
fn over_breakdown(t: &SetTrack, b: i64, n: i64) -> bool {
    labels_in(t, b, n).contains(&"breakdown")
}

/// Beyond Beatmatching ch. 5: let breakdowns play through; don't mix a breakdown into a
/// breakdown, a breakdown straight into a drop, or a drop into an intro.
fn intensity_notes(a: &SetTrack, out_bar: i64, n: i64, b: &SetTrack, in_bar: i64) -> Vec<String> {
    let (la, lb) = (labels_in(a, out_bar, n), labels_in(b, in_bar, n));
    let mut notes = Vec::new();
    let a_break = la.contains(&"breakdown");
    if a_break && lb.contains(&"breakdown") {
        notes.push("breakdown into breakdown - fine for a chill room, not the dance floor".to_string());
    } else if a_break {
        notes.push("mixing over the outgoing breakdown - better to let it play through".to_string());
    }
    if a_break && lb.contains(&"drop") {
        notes.push("breakdown straight into a drop can feel abrupt".to_string());
    }
    if la.contains(&"drop") && !lb.is_empty() && lb.iter().all(|l| *l == "intro") {
        notes.push("a drop into an intro can lose momentum".to_string());
    }
    notes
}

fn round(x: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    (x * k).round() / k
}

/// The set plan (`mixforge-plan/2`, as dj.import_set reads it) and the tracks left out, with why.
/// Mix points sit on 16-bar phrases counted from each track's first downbeat.
pub(crate) fn plan(tracks: Vec<SetTrack>, ask: &PlanAsk) -> Result<Value, String> {
    let mut warnings: Vec<String> = Vec::new();
    let default_bars = ask.bars.unwrap_or(16);
    let min_bars = 2 * default_bars;
    let mut usable = Vec::new();
    for t in tracks {
        let bar = 240.0 / t.tune.bpm;
        let bars = ((t.audio_end - t.first_downbeat) / bar).floor() as i64;
        if !ask.keep_variable && !t.tune.steady {
            warnings.push(format!("Skipped (tempo is not steady, e.g. a DJ set or live recording): {}", t.tune.title));
        } else if bars < min_bars {
            warnings.push(format!("Skipped (too short to mix): {}", t.tune.title));
        } else {
            usable.push(t);
        }
    }
    if usable.is_empty() {
        return Err("no mixable tracks".into());
    }
    // Versions of one song in the set.
    for (i, a) in usable.iter().enumerate() {
        for b in usable.iter().skip(i + 1) {
            if same_song(&a.tune, &b.tune) {
                warnings.insert(0, format!("Same song? {}  ~  {} (their titles)", a.tune.title, b.tune.title));
            }
        }
    }
    let usable = match ask.order {
        Order::Keep => usable,
        Order::Harmonic => harmonic_order(usable),
        Order::Rising => rising_order(usable),
    };
    let master = ask.master_bpm.unwrap_or_else(|| {
        let mut b: Vec<f64> = usable.iter().map(|t| t.tune.bpm).collect();
        b.sort_by(f64::total_cmp);
        let m = b.len() / 2;
        let median = if b.len().is_multiple_of(2) { (b[m - 1] + b[m]) / 2.0 } else { b[m] };
        round(median, 1)
    });
    let use_master = ask.master || ask.master_bpm.is_some();

    // The tempo path.
    let (mut mults, mut plays) = (Vec::new(), Vec::new());
    for t in &usable {
        let reference = if use_master { master } else { plays.last().copied().unwrap_or(master) };
        let mult = tempo_multiplier(t.tune.bpm, reference);
        let play = if use_master { master } else { t.tune.bpm * mult };
        if use_master && (master / (t.tune.bpm * mult) - 1.0).abs() > 0.08 {
            warnings.push(format!("{}: {} bpm stretched {:+.1}% (audible).", t.tune.title, t.tune.bpm, 100.0 * (master / (t.tune.bpm * mult) - 1.0)));
        }
        mults.push(mult);
        plays.push(play);
    }

    // A style per transition.
    let mut transitions: Vec<Value> = Vec::new();
    for i in 0..usable.len().saturating_sub(1) {
        let (a, b) = (&usable[i].tune, &usable[i + 1].tune);
        let (name, why) = if ask.style == "auto" { choose_style(a, b, plays[i], plays[i + 1]) } else { (ask.style.as_str(), "chosen".to_string()) };
        let (style_bars, ramp) = style_of(name);
        let bars = match ask.bars {
            Some(n) if name != "echo" => n,
            _ => style_bars,
        };
        if name == "quick" && why.contains("curveball") {
            warnings.push(format!("Curveball key move: {} ({}) -> {} ({}): quick 8-bar mix.", a.title, a.camelot, b.title, b.camelot));
        }
        if name == "echo" {
            warnings.push(format!("{why}: {} -> {} echoes out.", a.title, b.title));
        }
        transitions.push(json!({"style": name, "bars": bars, "ramp": ramp, "reason": why, "notes": []}));
    }

    // Mix points: in on the first downbeat, out on a 16-bar phrase that leaves room for the
    // transition (or near `minutes_per_track` of the track).
    let mut entries: Vec<Value> = Vec::new();
    let mut out_bars: Vec<Option<i64>> = Vec::new();
    for (i, t) in usable.iter().enumerate() {
        let mult = mults[i];
        let bar = 240.0 / (t.tune.bpm * mult);
        let total = ((t.audio_end - t.first_downbeat) / bar).floor() as i64;
        let n_in = if i > 0 { transitions[i - 1]["bars"].as_i64().unwrap_or(0) } else { 0 };
        let n = transitions.get(i).and_then(|x| x["bars"].as_i64()).unwrap_or(0);
        let cue_in = t.first_downbeat;
        let out_bar = if n > 0 {
            let earliest = n_in + 8;
            let latest = total - n;
            let on_phrase = |b: i64, step: i64| b.div_euclid(step) * step;
            let target = ask.minutes_per_track.map(|m| ((m * 60.0 / bar) as i64 - n).max(earliest));
            // On a section's start (at the track's own tempo), the transition clear of a
            // breakdown when one can be; else on a 16-bar phrase.
            let bounds: Vec<i64> =
                if mult == 1.0 { t.sections.iter().map(|x| x.0).filter(|b| (earliest..=latest).contains(b)).collect() } else { Vec::new() };
            let clear: Vec<i64> = bounds.iter().copied().filter(|&b| !over_breakdown(t, b, n)).collect();
            let cands = if clear.is_empty() { bounds } else { clear };
            let on_section = match target {
                Some(tg) => cands.iter().copied().min_by_key(|b| (b - tg).abs()),
                None => cands.iter().copied().max(),
            };
            let out_bar = on_section.unwrap_or_else(|| match target {
                Some(tg) => {
                    let b = ((tg as f64 / PHRASE_BARS as f64).round() as i64) * PHRASE_BARS;
                    let b = if b > latest { on_phrase(latest, PHRASE_BARS) } else { b };
                    b.max(earliest).min(latest.max(earliest))
                }
                None => [PHRASE_BARS, 8, 1].into_iter().map(|s| on_phrase(latest, s)).find(|&b| b >= earliest).unwrap_or(earliest),
            });
            if out_bar > latest {
                warnings.push(format!("{}: too short for its whole transition; it ends before the mix does.", t.tune.title));
            }
            Some(out_bar)
        } else {
            None
        };
        let out_start = out_bar.map(|b| round(t.first_downbeat + b as f64 * bar, 4));
        out_bars.push(out_bar);
        let gain = t.lufs.map_or(0.0, |l| round((TARGET_LUFS - l).clamp(-12.0, 6.0), 2));
        entries.push(json!({
            "path": t.tune.path, "title": t.tune.title, "artist": t.tune.artist, "bpm": t.tune.bpm,
            "tempo_multiplier": mult, "play_bpm": round(plays[i], 4), "stretch": round(plays[i] / (t.tune.bpm * mult), 6),
            "key": key_name(&t.tune.camelot), "camelot": t.tune.camelot, "gain_db": gain,
            "first_downbeat": round(t.first_downbeat, 4), "audio_end": round(t.audio_end, 4),
            "start": if i == 0 { 0.0 } else { round(cue_in, 4) }, "cue_in": round(cue_in, 4), "out_start": out_start,
            "transition_bars": n, "transition": transitions.get(i),
            "sections": t.sections.iter().map(|(b, l)| json!({"bar": b, "label": l, "time": round(t.first_downbeat + *b as f64 * bar, 4)})).collect::<Vec<_>>(),
            "fx": [], "nudge_ms": 0.0,
            "energy": t.tune.energy,
        }));
    }
    // Each transition's notes on what it overlaps (in on each track's first downbeat).
    for i in 0..usable.len().saturating_sub(1) {
        let (Some(Some(out_bar)), Some(tr)) = (out_bars.get(i), transitions.get(i)) else { continue };
        let n = tr["bars"].as_i64().unwrap_or(0);
        let notes = intensity_notes(&usable[i], *out_bar, n, &usable[i + 1], 0);
        if let Some(e) = entries.get_mut(i) {
            e["transition"]["notes"] = json!(notes);
        }
    }
    warnings.extend(journey_notes(&usable));
    Ok(json!({
        "format": "mixforge-plan/2", "made_by": "djforge", "master_bpm": master, "tempo_mode": if use_master { "master" } else { "ramp" },
        "bar_seconds": round(240.0 / master, 6), "sample_rate": 44100, "target_lufs": TARGET_LUFS, "master_fx": [],
        "tracks": entries, "warnings": warnings,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn tune(name: &str, bpm: f64, camelot: &str, energy: f64) -> Tune {
        Tune {
            path: format!("C:/music/{name}.mp3"),
            title: name.to_string(),
            artist: "Artist".into(),
            bpm,
            camelot: camelot.into(),
            energy: Some(energy),
            duration: Some(400.0),
            steady: true,
        }
    }

    fn track(t: Tune) -> SetTrack {
        SetTrack { tune: t, first_downbeat: 0.5, audio_end: 400.0, lufs: Some(-8.0), sections: Vec::new() }
    }

    fn ask(order: Order) -> PlanAsk {
        PlanAsk { order, master_bpm: None, master: false, bars: None, style: "auto".into(), minutes_per_track: None, keep_variable: false }
    }

    #[test]
    fn key_moves_follow_the_harmonic_mixing_guide() {
        let rel = |a, b| relation(a, b).unwrap();
        assert_eq!(rel("8A", "8A"), ("same key".into(), 0));
        assert_eq!(rel("8A", "9A"), ("+1 up".into(), 0));
        assert_eq!(rel("1A", "12A"), ("-1 down".into(), 0));
        assert_eq!(rel("8A", "8B"), ("8A→8B switch".into(), 0));
        assert_eq!(rel("8A", "10A"), ("+2 energy boost".into(), 1));
        assert_eq!(rel("8A", "3A"), ("+7 semitone boost".into(), 1));
        assert_eq!(rel("8B", "9A"), ("diagonal (related)".into(), 1));
        assert_eq!(rel("8A", "7B"), ("diagonal (related)".into(), 1));
        assert_eq!(rel("8A", "9B").1, 4, "the other diagonals clash");
        assert_eq!(rel("8A", "6A"), ("-2 wind down".into(), 2));
        assert_eq!(rel("8A", "2A").1, 4);
        assert!(relation("8A", "xx").is_none());
        assert_eq!((key_name("8A"), key_name("8B"), key_name("12A"), key_name("?")), ("Am".into(), "C".into(), "C#m".into(), String::new()));
    }

    #[test]
    fn versions_of_a_song_are_found_by_title() {
        let a = Tune { title: "Northern Lights (Original Mix)".into(), ..tune("x", 140.0, "8A", 7.0) };
        let b = Tune { title: "Some DJ - Northern Lights (Remix)".into(), ..tune("y", 140.0, "8A", 7.0) };
        let c = Tune { title: "Southern Nights".into(), ..tune("z", 140.0, "8A", 7.0) };
        assert!(same_song(&a, &b));
        assert!(!same_song(&a, &c));
        assert!(!same_song(&Tune { title: "(Intro)".into(), ..a.clone() }, &b), "no words: nothing to compare");
    }

    #[test]
    fn suggestions_rank_safe_moves_first_and_leave_out_what_doesnt_mix() {
        let cur = tune("Now", 140.0, "8A", 7.0);
        let pool = vec![
            tune("Same", 140.0, "8A", 7.0),
            tune("Up", 141.0, "9A", 7.0),
            tune("Clash", 140.0, "2A", 7.0),
            tune("Too fast", 160.0, "8A", 7.0),
            tune("Half", 70.0, "8A", 7.0),
            Tune { steady: false, ..tune("Live", 140.0, "8A", 7.0) },
            tune("Played", 140.0, "8A", 7.0),
            Tune { title: "Now (Remix)".into(), ..tune("Now remix", 140.0, "8A", 7.0) },
            tune("Jump", 140.0, "8A", 10.0),
        ];
        let set = vec![pool[6].clone()];
        let s = suggest(&cur, &pool, &set, Direction::Steady, 25);
        let names: Vec<&str> = s.iter().map(|v| v["title"].as_str().unwrap()).collect();
        assert_eq!(names.first(), Some(&"Same"));
        assert!(names.contains(&"Half"), "half time counts: {names:?}");
        for gone in ["Too fast", "Live", "Played", "Now"] {
            assert!(!names.contains(&gone), "{gone}: {names:?}");
        }
        assert_eq!(*names.last().unwrap(), "Now (Remix)", "the same song goes last");
        assert!(names.iter().position(|n| *n == "Jump").unwrap() > names.iter().position(|n| *n == "Up").unwrap(), "an energy jump of 3 costs");
        assert_eq!(s[0]["relation"], "same key");
        // Up prefers a small climb in tempo and energy.
        let up = suggest(&cur, &[tune("Steady", 140.0, "8A", 7.0), tune("Lift", 142.8, "9A", 8.0)], &[], Direction::Up, 5);
        assert_eq!(up[0]["title"], "Lift");
        assert_eq!(suggest(&cur, &pool, &set, Direction::Steady, 2).len(), 2);
    }

    #[test]
    fn a_plan_orders_the_set_and_puts_mix_points_on_phrases() {
        let tracks = vec![track(tune("C", 142.0, "10A", 8.0)), track(tune("A", 140.0, "8A", 7.0)), track(tune("B", 140.0, "9A", 7.0))];
        let p = plan(tracks.clone(), &ask(Order::Harmonic)).unwrap();
        let titles: Vec<&str> = p["tracks"].as_array().unwrap().iter().map(|t| t["title"].as_str().unwrap()).collect();
        assert!(titles == ["A", "B", "C"] || titles == ["C", "B", "A"], "{titles:?}");
        let rising = plan(tracks.clone(), &ask(Order::Rising)).unwrap();
        let titles: Vec<&str> = rising["tracks"].as_array().unwrap().iter().map(|t| t["title"].as_str().unwrap()).collect();
        assert_eq!(titles.last(), Some(&"C"));
        let kept = plan(tracks, &ask(Order::Keep)).unwrap();
        assert_eq!(kept["master_bpm"], 140.0);
        let t0 = &kept["tracks"][0];
        assert_eq!((t0["title"].as_str(), t0["start"].as_f64(), t0["gain_db"].as_f64()), (Some("C"), Some(0.0), Some(-2.0)));
        // Out on a 16-bar phrase from the first downbeat, leaving the transition room.
        let bar = 240.0 / 142.0;
        let out_bar = (t0["out_start"].as_f64().unwrap() - 0.5) / bar;
        assert!((out_bar - out_bar.round()).abs() < 1e-3 && out_bar.round() as i64 % 16 == 0, "{out_bar}");
        assert!(t0["out_start"].as_f64().unwrap() + 16.0 * bar <= 400.0);
        assert_eq!(kept["tracks"][2]["out_start"], Value::Null);
        // A +2 boost (10A -> 8A is -2: wind down) mixes as a blend; the plan reads back.
        let parsed = super::super::dj::plan::parse_plan(&kept.to_string()).unwrap();
        assert_eq!(parsed.tracks.len(), 3);
        assert_eq!(parsed.tracks[1].cue_in, 0.5);
    }

    #[test]
    fn a_plan_mixes_out_on_a_section_clear_of_breakdowns_and_notes_what_overlaps() {
        let secs = |v: &[(i64, &str)]| v.iter().map(|(b, l)| (*b, l.to_string())).collect::<Vec<_>>();
        // 140 bpm, 400 s: 233 bars. The outro starts on bar 200; a breakdown runs 168..200.
        let a = SetTrack {
            sections: secs(&[(0, "intro"), (16, "drop"), (48, "groove"), (112, "breakdown"), (144, "drop"), (168, "breakdown"), (200, "outro")]),
            ..track(tune("A", 140.0, "8A", 7.0))
        };
        let b = SetTrack { sections: secs(&[(0, "intro"), (32, "drop")]), ..track(tune("B", 140.0, "9A", 7.0)) };
        let p = plan(vec![a.clone(), b.clone()], &ask(Order::Keep)).unwrap();
        let bar = 240.0 / 140.0;
        let out_bar = ((p["tracks"][0]["out_start"].as_f64().unwrap() - 0.5) / bar).round();
        assert_eq!(out_bar, 200.0, "on the outro");
        assert_eq!(p["tracks"][0]["transition"]["notes"], json!([]));
        assert_eq!(p["tracks"][0]["sections"][1]["label"], "drop");
        // About 3.5 minutes: out near bar 106; 112 starts a breakdown, so the nearest clear start.
        let p = plan(vec![a.clone(), b.clone()], &PlanAsk { minutes_per_track: Some(3.5), ..ask(Order::Keep) }).unwrap();
        let out_bar = ((p["tracks"][0]["out_start"].as_f64().unwrap() - 0.5) / bar).round();
        assert_eq!(out_bar, 144.0, "the drop after the breakdown, not the breakdown");
        // Only breakdowns to mix out on: taken, with a note.
        let c = SetTrack { sections: secs(&[(0, "intro"), (16, "breakdown")]), ..track(tune("C", 140.0, "8A", 7.0)) };
        let p = plan(vec![c, b], &ask(Order::Keep)).unwrap();
        let notes = p["tracks"][0]["transition"]["notes"].to_string();
        assert!(notes.contains("outgoing breakdown"), "{notes}");
    }

    #[test]
    fn a_plan_warns_and_leaves_out_what_it_cant_mix() {
        let short = SetTrack { audio_end: 20.0, ..track(tune("Short", 140.0, "8A", 7.0)) };
        let live = track(Tune { steady: false, ..tune("Live", 140.0, "8A", 7.0) });
        let boost = track(tune("Boost", 140.0, "10A", 9.0));
        let p = plan(vec![track(tune("A", 140.0, "8A", 7.0)), short, live, boost.clone()], &ask(Order::Keep)).unwrap();
        let w: Vec<&str> = p["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
        assert!(w.iter().any(|w| w.contains("too short") && w.contains("Short")), "{w:?}");
        assert!(w.iter().any(|w| w.contains("not steady") && w.contains("Live")), "{w:?}");
        assert!(w.iter().any(|w| w.contains("Energy jumps")), "{w:?}");
        assert_eq!(p["tracks"].as_array().unwrap().len(), 2);
        assert_eq!(p["tracks"][0]["transition"]["style"], "quick", "a boost mixes quickly");
        // A big tempo jump echoes out; a master tempo stretches every track to it.
        let fast = track(tune("Fast", 150.0, "8A", 7.0));
        let p = plan(vec![track(tune("A", 140.0, "8A", 7.0)), fast.clone()], &ask(Order::Keep)).unwrap();
        assert_eq!(p["tracks"][0]["transition"]["style"], "echo");
        let p = plan(vec![track(tune("A", 140.0, "8A", 7.0)), fast], &PlanAsk { master_bpm: Some(140.0), ..ask(Order::Keep) }).unwrap();
        assert_eq!((p["tempo_mode"].as_str(), p["tracks"][1]["play_bpm"].as_f64()), (Some("master"), Some(140.0)));
        assert!(plan(vec![], &ask(Order::Keep)).is_err());
        // About this many minutes of each track.
        let p = plan(vec![track(tune("A", 120.0, "8A", 7.0)), boost], &PlanAsk { minutes_per_track: Some(3.0), ..ask(Order::Keep) }).unwrap();
        let out = p["tracks"][0]["out_start"].as_f64().unwrap();
        assert!((150.0..=220.0).contains(&out), "{out}");
    }
}

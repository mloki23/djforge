//! Set planning and library housekeeping: `library.suggest` (next-track suggestions),
//! `dj.plan_set` (the set planner) and `library.analyze`, each a background job
//! ([`super::jobs`]). By default djforge does the work itself ([`super::setplan`],
//! [`super::grids`]); with `with: mixforge` it runs mixforge's own code through the sidecar
//! `mixforge_agent.py` with the python in `DJFORGE_PYTHON` against the mixforge checkout in
//! `DJFORGE_MIXFORGE` ([`mixforge_agent`]); the app sets the runner up ([`Engine::set_agent`]), and
//! tests give a fake, so no test runs mixforge.
//!
//! Suggestions only read the libraries; planning and analysis keep analyses in djforge's cache
//! (or mixforge's, with mixforge), and planning writes its plan. No music file is written.

use super::decks::{bool_param, num};
use super::*;
use crate::cmd;
use serde_json::json;
use std::io::{BufRead as _, Read as _, Write as _};
use std::sync::Arc;

/// Runs a sidecar op: `(op, args, progress, stop)` → the op's result. `progress` is given each
/// progress report; `stop` says when to give up (the run then ends with an error).
pub type AgentRunner = Arc<dyn Fn(&str, &Value, &dyn Fn(Value), &dyn Fn() -> bool) -> std::result::Result<Value, String> + Send + Sync>;

/// The sidecar: JSON lines of progress, then a result or an error.
const MIXFORGE_AGENT: &str = include_str!("mixforge_agent.py");

/// The runner that runs mixforge's code through the sidecar.
pub fn mixforge_agent() -> AgentRunner {
    Arc::new(run_sidecar)
}

fn run_sidecar(op: &str, args: &Value, progress: &dyn Fn(Value), stop: &dyn Fn() -> bool) -> std::result::Result<Value, String> {
    let var = |name: &str, what: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty()).ok_or_else(|| format!("set {name} to {what}"));
    let python = var("DJFORGE_PYTHON", "the python.exe of mixforge's environment")?;
    let mixforge = var("DJFORGE_MIXFORGE", "the mixforge folder (the one holding the `mixforge` package)")?;
    let mut command = std::process::Command::new(&python);
    command
        .args(["-I", "-c", MIXFORGE_AGENT, &mixforge, op])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: the GUI must not flash a console.
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().map_err(|err| format!("could not run DJFORGE_PYTHON ({python}): {err}"))?;
    let input = serde_json::to_vec(args).map_err(|e| e.to_string())?;
    if let Some(mut pipe) = child.stdin.take() {
        let _ = std::thread::Builder::new().name("agent-stdin".into()).spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    // stdout: JSON lines, read as they come; stderr: kept for an error's last lines.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    if let Some(out) = child.stdout.take() {
        let _ = std::thread::Builder::new().name("agent-stdout".into()).spawn(move || {
            for line in std::io::BufReader::new(out).lines().map_while(std::result::Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    let err_text = Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(mut err) = child.stderr.take() {
        let keep = Arc::clone(&err_text);
        let _ = std::thread::Builder::new().name("agent-stderr".into()).spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if let Ok(mut s) = keep.lock() {
                    s.push_str(&String::from_utf8_lossy(buf.get(..n).unwrap_or_default()));
                    // Only the end is wanted.
                    if s.len() > 16_384 {
                        let cut = s.len() - 8_192;
                        let cut = (cut..s.len()).find(|i| s.is_char_boundary(*i)).unwrap_or(s.len());
                        s.drain(..cut);
                    }
                }
            }
        });
    }
    let mut answer: Option<std::result::Result<Value, String>> = None;
    loop {
        if stop() {
            kill_tree(&mut child);
            return Err("cancelled".into());
        }
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(line) => match serde_json::from_str::<Value>(&line) {
                Ok(v) if v.get("progress").is_some() => progress(v.get("progress").cloned().unwrap_or(Value::Null)),
                Ok(v) if v.get("result").is_some() => answer = Some(Ok(v.get("result").cloned().unwrap_or(Value::Null))),
                Ok(v) if v.get("error").is_some() => {
                    answer = Some(Err(v.get("error").and_then(Value::as_str).unwrap_or("mixforge failed").to_string()));
                }
                // Anything else (a worker's own printing) is not ours.
                _ => {}
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    answer.unwrap_or_else(|| {
        let err = err_text.lock().map(|s| s.clone()).unwrap_or_default();
        let lines: Vec<&str> = err.lines().collect();
        let tail = lines.get(lines.len().saturating_sub(5)..).unwrap_or_default().join("\n");
        Err(format!("mixforge gave no answer ({status}): {tail}"))
    })
}

/// Stops the sidecar and the workers it started (mixforge analyses in a process pool).
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0800_0000)
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

const SUGGEST: &str = "library.suggest";
const PLAN: &str = "dj.plan_set";
const ANALYZE: &str = "library.analyze";

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "library.suggest",
            "Suggest Next Tracks",
            [],
            None,
            "{from: path, set?: [paths already in the set], direction?: steady|up|down (default steady), limit?: 1..=200 (default 25), with?: djforge|mixforge (default djforge)} — a background job (returns {job}; see job.status): next-track suggestions after `from`, best first, from the library's tracks with a tempo and key (djforge's analysis, mixforge's, Mixed In Key's keys and energy), those taken out of the library left out: each {path, title, artist, bpm, camelot, key, energy, energy_delta, relation (same key, +1 up, -1 down, A→B switch, +2 energy boost, +7 semitone boost, -2 wind down, diagonal, curveball…), rank (0 safe … 4 curveball), bpm_delta_pct (half and double time count), duration, same_song_as (a track of the set with the same song's title), score (lower is better)}. up raises tempo and energy a step, down lowers them; tracks whose tempo isn't steady (DJ mixes) and those over 8 % off in tempo are left out. `from` needs a tempo and key (library.analyze). with mixforge: mixforge's own suggestions (needs DJFORGE_PYTHON, DJFORGE_MIXFORGE), also flagging similar melodies and saved pairings",
            always,
            suggest
        ),
        cmd!(
            noundo "dj.plan_set",
            "Plan DJ Set",
            [],
            None,
            "{tracks?: [paths], source?: path or [paths] (playlists .m3u/.m3u8, folders, files), out?: path for plan.json (default Music/djforge-plans/<first source's name>.plan.json), order?: keep|harmonic|rising (default keep: the order given), tempo?: ramp|master (default ramp: each track at its own tempo, gliding through transitions), bpm? (one master tempo), bars? (transition length), minutes_per_track? (play about this much of each), style?: auto|blend|quick|long|filter|echo (default auto), keep_variable?: bool, with?: djforge|mixforge (default djforge)} — a background job (returns {job}; see job.status, job.cancel): plans a set as mixforge's planner does, on djforge's own analysis (tracks not analysed yet are analysed first, into djforge's cache; keys and energy from Mixed In Key or mixforge where they have them): the order, a tempo path (half and double time count), a style per transition (key move, tempo jump), mix points (in on each first downbeat; out on a section's start, its transition clear of breakdowns, else a 16-bar phrase), transition notes on what overlaps (breakdowns, drops into intros), gains to -10 LUFS, warnings (curveball keys, same songs by title, energy jumps, boosts too close together, tracks too short or not steady). Writes the plan to `out` (load it with dj.import_set) and returns {plan, master_bpm, tempo_mode, tracks: [{path, title, artist, camelot, bpm, play_bpm, mix_in_s, mix_out_s (in the track's file), transition_out: {style, bars, notes}}], warnings, failed (files that couldn't be analysed), left_out (tracks not planned)}. with mixforge: mixforge's own planner (needs DJFORGE_PYTHON, DJFORGE_MIXFORGE)",
            always,
            plan_set
        ),
        cmd!(
            noundo "library.analyze",
            "Analyse Library Tracks",
            [],
            None,
            "{paths?: [paths], unanalysed?: bool (instead of paths: every track in the library neither djforge nor mixforge has analysed, those taken out of it left out), force?: bool (analyse again what is analysed already), with?: djforge|mixforge (default djforge), sections?: bool (mixforge only; default true: also all-in-one's sections, which runs in WSL and is slow)} — a background job (returns {job}; see job.status, job.cancel). djforge: its own analysis (beat grid, guided by the beat_this beat tracker when its model is installed; key; loudness; energy level), two files at a time, kept in its analysis cache (the decks and the library use it); recordings over 15 minutes (DJ mixes) are left out; result {analysed, left_out, failed: [{path, error}], tracks: [{path, bpm, first_downbeat, steady, key, energy, lufs}]}. mixforge: its analysis through its sidecar, stored in mixforge's own library as `mixforge analyze` does; result {analysed, failed, tracks: [{path, title, bpm, camelot, …}]}. Progress {stage, done, total, current, failed}. library.health lists the files that need it. Music files are only read",
            always,
            analyze
        ),
    ]
}

fn runner(e: &Engine, cmd: &str) -> Result<AgentRunner> {
    e.agent.clone().ok_or_else(|| {
        bad(cmd, "mixforge isn't set up for this engine: run it in djforge (or djforge-cli mcp), with DJFORGE_PYTHON and DJFORGE_MIXFORGE set")
    })
}

/// Starts `op` with `args` as a `kind` job for `cmd`.
fn start_op(e: &mut Engine, cmd: &str, kind: &'static str, op: &'static str, args: Value) -> Result<Value> {
    let run = runner(e, cmd)?;
    super::jobs::start(e, cmd, kind, move |ctx| {
        let progress = |v: Value| ctx.progress(v);
        let stop = || ctx.cancelled();
        run(op, &args, &progress, &stop).map_err(|why| bad(cmd_name(op), why))
    })
}

fn cmd_name(op: &str) -> &'static str {
    match op {
        "suggest" => SUGGEST,
        "plan" => PLAN,
        _ => ANALYZE,
    }
}

/// A path parameter: a file that may be read.
fn readable(cmd: &str, path: &str) -> Result<String> {
    crate::file_access::check_read(path).map_err(|why| bad(cmd, why))?;
    if crate::io::size_and_mtime(path).is_none() {
        return Err(bad(cmd, format!("{path}: no such file")));
    }
    Ok(path.to_string())
}

fn paths_param(cmd: &str, p: &Value, key: &str) -> Result<Vec<String>> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(a)) => {
            a.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| bad(cmd, format!("`{key}` must be paths (strings)")))).collect()
        }
        Some(_) => Err(bad(cmd, format!("`{key}` must be a path or a list of paths"))),
    }
}

fn suggest(e: &mut Engine, p: &Value) -> Result<Value> {
    let from = str_param(p, "from").filter(|s| !s.trim().is_empty()).ok_or_else(|| bad(SUGGEST, "`from` required: the track to follow"))?;
    let from = readable(SUGGEST, from)?;
    let set = paths_param(SUGGEST, p, "set")?;
    let direction = match str_param(p, "direction") {
        None => "steady",
        Some(d @ ("steady" | "up" | "down")) => d,
        Some(_) => return Err(bad(SUGGEST, "`direction` must be steady, up or down")),
    };
    let limit = match p.get("limit") {
        None | Some(Value::Null) => 25,
        Some(v) => v.as_u64().filter(|n| (1..=200).contains(n)).ok_or_else(|| bad(SUGGEST, "`limit` must be 1..=200"))?,
    };
    match with_param(SUGGEST, p)? {
        With::Djforge => suggest_own(e, &from, &set, direction, limit as usize),
        With::Mixforge => {
            // Tracks taken out of djforge's library aren't suggested.
            let exclude = e.library.removed_paths().to_vec();
            let args = json!({"from": from, "set": set, "direction": direction, "limit": limit, "exclude": exclude});
            start_op(e, SUGGEST, "suggest", "suggest", args)
        }
    }
}

/// Whose code does the work.
enum With {
    Djforge,
    Mixforge,
}

fn with_param(cmd: &str, p: &Value) -> Result<With> {
    match str_param(p, "with") {
        None | Some("djforge") => Ok(With::Djforge),
        Some("mixforge") => Ok(With::Mixforge),
        Some(_) => Err(bad(cmd, "`with` must be djforge or mixforge")),
    }
}

/// A library track as suggestions see it: `None` without a tempo or a key. Its tempo is steady
/// unless djforge's analysis says otherwise or it's a long recording (a DJ mix).
fn tune_of(t: &super::library::LibraryTrack, cache: Option<&std::path::Path>) -> Option<super::setplan::Tune> {
    let bpm = t.bpm.filter(|b| b.is_finite() && *b > 0.0)?;
    let camelot = t.key.clone().filter(|k| !k.is_empty())?;
    let long = t.length_s.is_some_and(|l| l > soundcraft_dsp::beatgrid::LONG_RECORDING_S);
    let steady = !long && cache.and_then(|c| super::grids::kept_for(c, &t.path)).and_then(|a| a.grid).is_none_or(|g| g.steady);
    Some(super::setplan::Tune {
        path: t.path.clone(),
        title: t.title.clone(),
        artist: t.artist.clone(),
        bpm,
        camelot,
        energy: t.energy,
        duration: t.length_s,
        steady,
    })
}

/// djforge's own suggestions, from its library (djforge's, mixforge's and Mixed In Key's analysis).
fn suggest_own(e: &mut Engine, from: &str, set: &[String], direction: &str, limit: usize) -> Result<Value> {
    let snap = e.library.snapshot_for(SUGGEST)?;
    if snap.tracks().is_empty() && e.library.loading() {
        return Err(bad(SUGGEST, "the library is being read for the first time: ask again in a moment"));
    }
    let cache = e.grid_cache.as_ref().map(|c| c.0.clone());
    let Some(current) = snap.find(from).and_then(|t| tune_of(t, cache.as_deref())) else {
        return Err(bad(SUGGEST, format!("{from} has no tempo or key yet: analyse it first (library.analyze)")));
    };
    let in_set: Vec<_> = set.iter().filter_map(|p| snap.find(p)).filter_map(|t| tune_of(t, cache.as_deref())).collect();
    // Tracks taken out of djforge's library aren't suggested.
    let removed = e.library.removed_keys();
    let direction = match direction {
        "up" => super::setplan::Direction::Up,
        "down" => super::setplan::Direction::Down,
        _ => super::setplan::Direction::Steady,
    };
    super::jobs::start(e, SUGGEST, "suggest", move |ctx| {
        let tracks = snap.tracks();
        let mut pool = Vec::with_capacity(tracks.len());
        for (i, t) in tracks.iter().enumerate() {
            if ctx.cancelled() {
                return Err(crate::EngineError::Io("cancelled".into()));
            }
            if i % 100 == 0 {
                ctx.progress(json!({"stage": "reading the library", "done": i, "total": tracks.len()}));
            }
            if removed.contains(&super::library::path_key(&t.path)) {
                continue;
            }
            pool.extend(tune_of(t, cache.as_deref()));
        }
        Ok(Value::Array(super::setplan::suggest(&current, &pool, &in_set, direction, limit)))
    })
}

fn plan_set(e: &mut Engine, p: &Value) -> Result<Value> {
    let mut sources = paths_param(PLAN, p, "tracks")?;
    sources.extend(paths_param(PLAN, p, "source")?);
    if sources.is_empty() {
        return Err(bad(PLAN, "give `tracks` (paths) or `source` (a playlist, folder or files)"));
    }
    for s in &sources {
        crate::file_access::check_read(s).map_err(|why| bad(PLAN, why))?;
    }
    let out = match str_param(p, "out").filter(|s| !s.trim().is_empty()) {
        Some(o) => o.to_string(),
        None => default_plan_path(sources.first().map(String::as_str))?,
    };
    crate::file_access::check_write(&out).map_err(|why| bad(PLAN, why))?;
    let pick = |key: &str, allowed: &[&str], default: &str| -> Result<String> {
        match str_param(p, key) {
            None => Ok(default.to_string()),
            Some(v) if allowed.contains(&v) => Ok(v.to_string()),
            Some(_) => Err(bad(PLAN, format!("`{key}` must be one of {}", allowed.join(", ")))),
        }
    };
    let order = pick("order", &["keep", "harmonic", "rising"], "keep")?;
    let tempo = pick("tempo", &["ramp", "master"], "ramp")?;
    let style = pick("style", &["auto", "blend", "quick", "long", "filter", "echo"], "auto")?;
    let bpm = num(PLAN, p, "bpm", 60.0..=200.0)?;
    let bars = match p.get("bars") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().filter(|b| (1..=128).contains(b)).ok_or_else(|| bad(PLAN, "`bars` must be 1..=128"))?),
    };
    let minutes = num(PLAN, p, "minutes_per_track", 0.5..=60.0)?;
    let keep_variable = bool_param(PLAN, p, "keep_variable", Some(false))?;
    if let With::Mixforge = with_param(PLAN, p)? {
        let args = json!({"sources": sources, "out": out, "order": order, "tempo": tempo, "style": style, "bpm": bpm, "bars": bars,
            "minutes_per_track": minutes, "keep_variable": keep_variable});
        return start_op(e, PLAN, "plan", "plan", args);
    }
    let Some((cache, beat_tracker)) = e.grid_cache.clone() else {
        return Err(bad(PLAN, "djforge's analysis cache isn't set up: djforge keeps its analyses when it runs as the app"));
    };
    let ask = super::setplan::PlanAsk {
        order: match order.as_str() {
            "harmonic" => super::setplan::Order::Harmonic,
            "rising" => super::setplan::Order::Rising,
            _ => super::setplan::Order::Keep,
        },
        master_bpm: bpm,
        master: tempo == "master",
        bars: bars.and_then(|b| i64::try_from(b).ok()),
        style,
        minutes_per_track: minutes,
        keep_variable,
    };
    let snap = e.library.snapshot_for(PLAN).ok();
    let grids = super::grids::GridPlan { cache, analyse: true, beat_tracker, again: false };
    super::jobs::start(e, PLAN, "plan", move |ctx| plan_own(ctx, &sources, &out, &ask, snap.as_deref(), &grids))
}

/// The audio files of `sources`: playlists (.m3u, .m3u8: paths, or paths beside the playlist),
/// folders (their audio files, in subfolders too, by name) and files.
fn set_files(sources: &[String]) -> std::result::Result<Vec<String>, String> {
    use std::path::{Path, PathBuf};
    let audio =
        |p: &Path| p.extension().and_then(|x| x.to_str()).is_some_and(|x| super::library::AUDIO_EXTENSIONS.iter().any(|a| x.eq_ignore_ascii_case(a)));
    let mut out = Vec::new();
    for s in sources {
        let p = Path::new(s);
        let ext = p.extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase);
        if crate::io::dir_found(p) {
            let mut found: Vec<PathBuf> = Vec::new();
            let mut todo = vec![p.to_path_buf()];
            while let Some(dir) = todo.pop() {
                let (dirs, files, _) = crate::io::list_folder(&dir, super::library::MAX_FOLDER_ENTRIES).map_err(|e| e.to_string())?;
                todo.extend(dirs);
                found.extend(files.into_iter().filter(|f| audio(f)));
                if found.len() > super::dj::plan::MAX_PLAN_TRACKS {
                    return Err(format!("{s}: over {} audio files, too many for one set", super::dj::plan::MAX_PLAN_TRACKS));
                }
            }
            found.sort();
            out.extend(found.into_iter().map(|f| f.to_string_lossy().into_owned()));
        } else if matches!(ext.as_deref(), Some("m3u" | "m3u8")) {
            let bytes = crate::io::read_file(p).map_err(|e| e.to_string())?;
            let text = String::from_utf8_lossy(&bytes);
            let base = p.parent().unwrap_or(Path::new(""));
            for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let f = if Path::new(line).is_absolute() { PathBuf::from(line) } else { base.join(line) };
                if crate::io::size_and_mtime(&f).is_some() {
                    out.push(f.to_string_lossy().into_owned());
                }
            }
        } else if audio(p) {
            out.push(s.clone());
        } else {
            return Err(format!("not a playlist, folder or audio file: {s}"));
        }
    }
    Ok(out)
}

/// djforge's own set plan: each track's analysis (kept, else made now), then the plan, written to `out`.
fn plan_own(
    ctx: &super::jobs::JobCtx,
    sources: &[String],
    out: &str,
    ask: &super::setplan::PlanAsk,
    snap: Option<&super::library::Snapshot>,
    grids: &super::grids::GridPlan,
) -> Result<Value> {
    let fail = |why: String| bad(PLAN, why);
    let paths = set_files(sources).map_err(fail)?;
    if paths.is_empty() {
        return Err(bad(PLAN, "no audio files in the tracks given"));
    }
    if paths.len() > super::dj::plan::MAX_PLAN_TRACKS {
        return Err(bad(PLAN, format!("{} tracks: a plan holds at most {}", paths.len(), super::dj::plan::MAX_PLAN_TRACKS)));
    }
    let (mut tracks, mut failed, mut left_out) = (Vec::new(), Vec::new(), Vec::new());
    for (i, path) in paths.iter().enumerate() {
        if ctx.cancelled() {
            return Err(crate::EngineError::Io("cancelled".into()));
        }
        let name = std::path::Path::new(path).file_name().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
        ctx.progress(
            json!({"stage": "analysing (kept analyses are reused)", "done": i, "total": paths.len(), "current": name, "failed": failed.len()}),
        );
        if let Err(why) = crate::file_access::check_read(path) {
            failed.push(json!({"path": path, "error": why}));
            continue;
        }
        let a = match super::grids::analysis_of_file(grids, path, ctx.cancel_flag()) {
            Ok(Some(a)) => a,
            Ok(None) => {
                left_out.push(path.clone());
                continue;
            }
            Err(error) => {
                failed.push(json!({"path": path, "error": error}));
                continue;
            }
        };
        let Some(g) = a.grid else {
            failed.push(json!({"path": path, "error": "no beat grid found"}));
            continue;
        };
        let known = snap.and_then(|s| s.find(path));
        let stem = std::path::Path::new(path).file_stem().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
        let tune = super::setplan::Tune {
            path: path.clone(),
            title: known.map_or(stem, |t| t.title.clone()),
            artist: known.map(|t| t.artist.clone()).unwrap_or_default(),
            bpm: g.bpm,
            camelot: known.and_then(|t| t.key.clone()).or_else(|| a.key.map(|k| k.0)).unwrap_or_default(),
            energy: known.and_then(|t| t.energy).or_else(|| a.energy.map(|e| f64::from(e.level))),
            duration: Some(g.duration),
            steady: g.steady,
        };
        tracks.push(super::setplan::SetTrack {
            tune,
            first_downbeat: g.first_downbeat,
            audio_end: g.audio_end,
            lufs: a.energy.map(|e| e.lufs),
            sections: a.sections.unwrap_or_default(),
        });
    }
    if ctx.cancelled() {
        return Err(crate::EngineError::Io("cancelled".into()));
    }
    ctx.progress(json!({"stage": "planning", "tracks": tracks.len()}));
    let planned = tracks.len();
    let plan = super::setplan::plan(tracks, ask).map_err(fail)?;
    let text = serde_json::to_string_pretty(&plan).map_err(|e| bad(PLAN, e.to_string()))?;
    if let Some(dir) = std::path::Path::new(out).parent().filter(|d| !d.as_os_str().is_empty()) {
        crate::io::make_dir(dir)?;
    }
    crate::io::write_file(out, text.as_bytes())?;
    let rows: Vec<Value> = plan["tracks"]
        .as_array()
        .map(|ts| {
            ts.iter()
                .map(|t| {
                    let tr = &t["transition"];
                    json!({"path": t["path"], "title": t["title"], "artist": t["artist"], "camelot": t["camelot"], "bpm": t["bpm"],
                        "play_bpm": t["play_bpm"], "mix_in_s": t["cue_in"], "mix_out_s": t["out_start"],
                        "transition_out": if tr.is_null() { Value::Null } else { json!({"style": tr["style"], "bars": tr["bars"], "notes": [tr["reason"]]}) }})
                })
                .collect()
        })
        .unwrap_or_default();
    let in_plan = rows.len();
    Ok(json!({"plan": out, "master_bpm": plan["master_bpm"], "tempo_mode": plan["tempo_mode"], "tracks": rows, "warnings": plan["warnings"],
        "failed": failed, "left_out": planned - in_plan + left_out.len()}))
}

/// Where a plan goes without `out`: `Music/djforge-plans/<source name>.plan.json` (beside prep's
/// folder), a number added when that file is there already.
fn default_plan_path(source: Option<&str>) -> Result<String> {
    let dir = super::prep::default_root().map_err(|_| bad(PLAN, "no Music folder known: give `out`"))?.with_file_name("djforge-plans");
    let stem = source.and_then(|s| std::path::Path::new(s).file_stem()).map_or_else(|| "set".to_string(), |s| s.to_string_lossy().into_owned());
    let mut path = dir.join(format!("{stem}.plan.json"));
    let mut n = 2;
    while crate::io::size_and_mtime(&*path.to_string_lossy()).is_some() && n < 1000 {
        path = dir.join(format!("{stem} {n}.plan.json"));
        n += 1;
    }
    Ok(path.to_string_lossy().into_owned())
}

fn analyze(e: &mut Engine, p: &Value) -> Result<Value> {
    let unanalysed = bool_param(ANALYZE, p, "unanalysed", Some(false))?;
    let mut paths = paths_param(ANALYZE, p, "paths")?;
    if unanalysed {
        paths.extend(super::library::unanalysed(e, ANALYZE)?);
        if paths.is_empty() {
            return Err(bad(ANALYZE, "every track in the library is analysed"));
        }
    }
    if paths.is_empty() {
        return Err(bad(ANALYZE, "`paths` required: the files to analyse (or `unanalysed`: every track not analysed yet)"));
    }
    let paths: Vec<String> = paths.iter().map(|s| readable(ANALYZE, s)).collect::<Result<_>>()?;
    let force = bool_param(ANALYZE, p, "force", Some(false))?;
    match str_param(p, "with") {
        None | Some("djforge") => {
            let Some((cache, beat_tracker)) = e.grid_cache.clone() else {
                return Err(bad(ANALYZE, "djforge's analysis cache isn't set up: djforge keeps its analyses when it runs as the app"));
            };
            let plan = super::grids::GridPlan { cache, analyse: true, beat_tracker, again: force };
            super::jobs::start(e, ANALYZE, "analyse", move |ctx| super::grids::analyse_job(ctx, &plan, &paths))
        }
        Some("mixforge") => {
            let sections = bool_param(ANALYZE, p, "sections", Some(true))?;
            start_op(e, ANALYZE, "analyze", "analyze", json!({"paths": paths, "force": force, "sections": sections}))
        }
        Some(_) => Err(bad(ANALYZE, "`with` must be djforge or mixforge")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn wait(e: &mut Engine, v: &Value) -> Value {
        let id = v["job"].as_u64().unwrap();
        let start = std::time::Instant::now();
        loop {
            let s = e.execute("job.status", &json!({"job": id})).unwrap();
            if s["state"] != "running" && s["state"] != "stopping" {
                return s;
            }
            assert!(start.elapsed().as_secs() < 10, "{s}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn suggest_plan_and_analyze_run_mixforge_as_jobs_with_checked_params() {
        let dir = std::env::temp_dir().join(format!("djforge-agent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let track = dir.join("a.wav");
        std::fs::write(&track, b"x").unwrap();
        let track = track.to_string_lossy().into_owned();
        let mut e = Engine::default();
        // Without mixforge set up: refused, saying so.
        let err = e.execute("library.suggest", &json!({"from": track, "with": "mixforge"})).unwrap_err().to_string();
        assert!(err.contains("mixforge isn't set up"), "{err}");
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let log = Arc::clone(&seen);
        e.set_agent(Arc::new(move |op: &str, args: &Value, progress: &dyn Fn(Value), _stop: &dyn Fn() -> bool| {
            log.lock().unwrap().push((op.to_string(), args.clone()));
            progress(json!({"done": 1, "total": 1}));
            Ok(json!({"op": op}))
        }));
        let s = {
            let v = e.execute("library.suggest", &json!({"from": track, "direction": "up", "with": "mixforge"})).unwrap();
            wait(&mut e, &v)
        };
        assert_eq!(s["result"]["op"], "suggest");
        assert_eq!(s["progress"]["done"], 1);
        let out = dir.join("set.plan.json").to_string_lossy().into_owned();
        let s = {
            let v = e
                .execute("dj.plan_set", &json!({"tracks": [track], "out": out, "order": "harmonic", "minutes_per_track": 5, "with": "mixforge"}))
                .unwrap();
            wait(&mut e, &v)
        };
        assert_eq!(s["state"], "done");
        {
            let v = e.execute("library.analyze", &json!({"paths": [track], "with": "mixforge"})).unwrap();
            wait(&mut e, &v)
        };
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls[0].1["direction"], "up");
        assert_eq!(calls[0].1["limit"], 25);
        assert_eq!(calls[1].1["order"], "harmonic");
        assert_eq!(calls[1].1["sources"][0], json!(track));
        assert_eq!(calls[2].1["sections"], true);
        // Bad parameters never reach mixforge.
        assert!(e.execute("library.suggest", &json!({"from": track, "direction": "sideways"})).is_err());
        assert!(e.execute("library.suggest", &json!({"from": dir.join("none.wav").to_string_lossy()})).is_err());
        assert!(e.execute("library.analyze", &json!({})).is_err());
        assert_eq!(seen.lock().unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mono four-on-the-floor loop: a kick on every beat and a hat between, `secs` long.
    fn drums(bpm: f64, secs: usize) -> soundcraft_audio_io::AudioBuffer {
        let sr = 44_100.0;
        let beat = 60.0 / bpm;
        let x: Vec<f32> = (0..(secs as f64 * sr) as usize)
            .map(|i| {
                let t = i as f64 / sr;
                let in_beat = t % beat;
                let kick = (-in_beat * 30.0).exp() * (std::f64::consts::TAU * 55.0 * in_beat).sin();
                let off = (t + beat / 2.0) % beat;
                let hat = (-off * 300.0).exp() * if (i * 7919) % 13 < 6 { 0.3 } else { -0.3 };
                (0.6 * kick + hat) as f32
            })
            .collect();
        soundcraft_audio_io::AudioBuffer { sample_rate: sr as u32, channels: vec![x] }
    }

    #[test]
    fn djforge_plans_a_set_on_its_own_analysis_and_dj_import_set_reads_it() {
        let dir = std::env::temp_dir().join(format!("djforge-own-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("music")).unwrap();
        let wav = |name: &str, bpm: f64| {
            let path = dir.join("music").join(name);
            let buf = drums(bpm, 75);
            std::fs::write(&path, soundcraft_audio_io::encode(&buf, &soundcraft_audio_io::EncodeOptions::default()).unwrap()).unwrap();
            path.to_string_lossy().into_owned()
        };
        let a = wav("a.wav", 126.0);
        let _b = wav("b.wav", 128.0);
        std::fs::write(
            dir.join("set.m3u8"),
            "#EXTM3U
music/b.wav
music/missing.wav
",
        )
        .unwrap();
        let mut e = Engine::default();
        let out = dir.join("plans").join("set.plan.json").to_string_lossy().into_owned();
        let refused = e.execute("dj.plan_set", &json!({"tracks": [&a], "out": &out})).unwrap_err().to_string();
        assert!(refused.contains("analysis cache isn't set up"), "{refused}");
        e.set_grid_cache(dir.join("grids"), false);
        let v = e.execute("dj.plan_set", &json!({"tracks": [&a], "source": dir.join("set.m3u8").to_string_lossy(), "out": &out})).unwrap();
        let id = v["job"].as_u64().unwrap();
        let start = std::time::Instant::now();
        let s = loop {
            let s = e.execute("job.status", &json!({"job": id})).unwrap();
            if s["state"] != "running" {
                break s;
            }
            assert!(start.elapsed().as_secs() < 300, "{s}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(s["state"], "done", "{s}");
        let r = &s["result"];
        assert_eq!(r["tracks"].as_array().unwrap().len(), 2, "{r}");
        assert!(r["tracks"][0]["path"].as_str().unwrap().ends_with("a.wav"));
        assert!((r["tracks"][0]["bpm"].as_f64().unwrap() - 126.0).abs() < 0.5, "{r}");
        assert!(r["tracks"][0]["mix_out_s"].as_f64().is_some() && r["tracks"][1]["mix_out_s"].is_null(), "{r}");
        let text = std::fs::read_to_string(&out).unwrap();
        let plan = super::super::dj::plan::parse_plan(&text).unwrap();
        assert_eq!(plan.tracks.len(), 2);
        // The kept analyses hold the sections; one kept before sections were gets them added when
        // a plan needs them, the rest of it as it was.
        let kept: Vec<_> = std::fs::read_dir(dir.join("grids")).unwrap().map(|f| f.unwrap().path()).collect();
        assert_eq!(kept.len(), 2);
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&kept[0]).unwrap()).unwrap();
        assert!(v["sections"].is_array(), "{v}");
        let before = v.clone();
        v.as_object_mut().unwrap().remove("sections");
        std::fs::write(&kept[0], v.to_string()).unwrap();
        let w = e.execute("dj.plan_set", &json!({"tracks": [&a, &_b], "out": &out})).unwrap();
        let id = w["job"].as_u64().unwrap();
        let s = loop {
            let s = e.execute("job.status", &json!({"job": id})).unwrap();
            if s["state"] != "running" {
                break s;
            }
            assert!(start.elapsed().as_secs() < 300, "{s}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(s["state"], "done", "{s}");
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&kept[0]).unwrap()).unwrap();
        assert_eq!(after, before);
        // A playlist with nothing in it is refused.
        std::fs::write(
            dir.join("empty.m3u"),
            "#EXTM3U
",
        )
        .unwrap();
        let v = e.execute("dj.plan_set", &json!({"source": dir.join("empty.m3u").to_string_lossy(), "out": &out})).unwrap();
        let s = wait(&mut e, &v);
        assert!(s["error"].as_str().unwrap_or_default().contains("no audio files"), "{s}");
        // A track with no tempo or key in the library can't be followed.
        let err = e.execute("library.suggest", &json!({"from": &a})).unwrap_err().to_string();
        assert!(err.contains("analyse it first") || err.contains("library"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

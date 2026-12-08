//! The "apply to the live graph" layer behind a trait, so the server runs in tests without PipeWire.
use crate::config::{db_to_vol, names, Config, InputKind};
use crate::pw::{self, Graph};
use crate::stemcfg::StemsCfg;
use crate::stems::{Session, Shared};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wavelink_proto as p;

pub trait Backend: Send + Sync + 'static {
    /// Push one applied command into the graph; `cfg` is the config after the change.
    fn apply(&self, cfg: &Config, cmd: &p::Command);
    /// Called ~15 times a second while at least one client wants meters (`want` = true) or an input has N on
    /// (then, with `want` false, only those inputs' pre taps run: the hub's auto-normalize, #93), and once
    /// more when that ends. Returns the levels since the previous call.
    fn meters(&self, cfg: &Config, want: bool) -> Option<p::Meters>;
    /// Whether the node's props say it is an AirPlay/RAOP sink (#35), whatever its name.
    fn node_is_raop(&self, _node: &str) -> bool {
        false
    }
    /// Newest graph snapshot for full windows; None when PipeWire is not readable.
    fn graph_wire(&self) -> Option<pw::GraphWire> {
        None
    }
    /// The config bus (its `id`) whose node this is: its `names::bus(id)` node or its Hardware `target`. None = not a bus.
    fn bus_for_node(&self, _cfg: &Config, _node: u64) -> Option<String> {
        None
    }
    /// Drop any cached graph so the next read is fresh.
    fn refresh_graph(&self) {}
    /// Apply a live write that is not a bus volume/mute (those go through `apply`).
    fn pw(&self, _cmd: &p::PwCmd) {}
    /// Newest `sysmon::Stats` (as JSON) for full windows' SYSTEM panel, None when nothing new. Polled every
    /// 500 ms; `want` false (no full window left) stops the monitor.
    fn stats(&self, _want: bool) -> Option<serde_json::Value> {
        None
    }
    /// Restart the engine (`full`: PipeWire too) for a remote window's Restart audio button.
    fn restart(&self, _full: bool) {}
    /// Start (`set`: a remote window's stems settings) or stop (None) the hub's stems session (#94).
    fn stems(&self, _cfg: &Config, _set: Option<StemsCfg>) {}
    /// The hub's stems notes, clock and status, and whether a session runs. None = no stems here.
    fn stems_shared(&self) -> Option<(Shared, bool)> {
        None
    }
}

/// The real thing: wpctl/pw-cli on the same nodes the GUI drives, meters from pw-record taps.
pub struct PwBackend {
    graph: Mutex<(Instant, Option<Graph>)>,
    taps: Mutex<Taps>,
    stats: Mutex<Option<std::sync::mpsc::Receiver<crate::sysmon::Stats>>>,
    /// The stems session a remote window runs here (#94), and the notes it shares.
    stems: Mutex<(Shared, Option<Session>)>,
}

impl Default for PwBackend {
    fn default() -> Self {
        PwBackend { graph: Mutex::new((Instant::now() - Duration::from_secs(60), None)), taps: Mutex::new(Taps::default()), stats: Mutex::new(None), stems: Mutex::new((Shared::new(), None)) }
    }
}

impl PwBackend {
    /// Node id by name from a graph at most 2 s old (re-read once when the name is missing).
    fn node_id(&self, name: &str) -> Option<u64> {
        let mut g = self.graph.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            if attempt == 1 || g.0.elapsed() > Duration::from_secs(2) || g.1.is_none() {
                *g = (Instant::now(), Graph::read());
            }
            if let Some(id) = g.1.as_ref().and_then(|gr| gr.node(name)).map(|n| n.id) {
                return Some(id);
            }
        }
        None
    }

    /// Node id and whether its props say AirPlay (for the #35 ceiling).
    fn node(&self, name: &str) -> Option<(u64, bool)> {
        let id = self.node_id(name)?;
        let g = self.graph.lock().unwrap_or_else(|e| e.into_inner());
        Some((id, g.1.as_ref().and_then(|gr| gr.node(name)).map_or(false, |n| n.raop)))
    }

    fn graph(&self) -> Option<Graph> {
        let mut g = self.graph.lock().unwrap_or_else(|e| e.into_inner());
        if g.0.elapsed() > Duration::from_secs(2) || g.1.is_none() {
            *g = (Instant::now(), Graph::read());
        }
        g.1.clone()
    }
}

impl Backend for PwBackend {
    fn refresh_graph(&self) {
        self.graph.lock().unwrap_or_else(|e| e.into_inner()).1 = None;
    }

    fn graph_wire(&self) -> Option<pw::GraphWire> {
        self.graph().as_ref().map(pw::GraphWire::from)
    }

    fn bus_for_node(&self, cfg: &Config, node: u64) -> Option<String> {
        let g = self.graph()?;
        let name = g.nodes.iter().find(|n| n.id == node)?.name.clone();
        cfg.buses.iter().find_map(|b| {
            let target = matches!(&b.kind, crate::config::BusKind::Hardware { target } if *target == name);
            (names::bus(&b.id) == name || target).then(|| b.id.clone())
        })
    }

    fn pw(&self, cmd: &p::PwCmd) {
        match cmd {
            p::PwCmd::SetVolume { id, v } => pw::set_volume(*id, *v),
            p::PwCmd::SetVolumeMute { id, v, mute } => pw::set_volume_mute(*id, *v, *mute),
            p::PwCmd::SetMute { id, mute } => pw::set_mute(*id, *mute),
            p::PwCmd::SetEq { id, eq } => pw::set_eq(*id, eq),
            p::PwCmd::SetRack { id, rack } => match serde_json::from_value::<crate::config::Rack>(rack.clone()) {
                Ok(r) => pw::set_rack(*id, &r),
                Err(e) => eprintln!("pw set_rack: bad rack: {e}"),
            },
            p::PwCmd::MoveStream { serial, sink } => pw::move_stream(*serial, sink),
            p::PwCmd::Link { out, inp } => pw::link(out, inp),
            p::PwCmd::LinkSide { out, inp, side } => match serde_json::from_value::<pw::Side>(serde_json::Value::String(side.clone())) {
                Ok(sd) => pw::link_side(out, inp, sd),
                Err(e) => eprintln!("pw link_side: bad side {side:?}: {e}"),
            },
        }
    }

    fn node_is_raop(&self, node: &str) -> bool {
        self.node(node).is_some_and(|(_, raop)| raop)
    }

    fn stats(&self, want: bool) -> Option<serde_json::Value> {
        let mut rx = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        if !want {
            *rx = None; // the monitor thread ends at its next send
            return None;
        }
        let rx = rx.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            crate::sysmon::spawn(tx);
            rx
        });
        rx.try_iter().last().and_then(|s| serde_json::to_value(s).ok())
    }

    fn restart(&self, full: bool) {
        // the hub is the engine: the script runs in its own unit, or it would die with the engine mid-way
        if let Ok(mut c) = crate::engine::restart_cmd(full, true).spawn() {
            std::thread::spawn(move || c.wait());
        }
    }

    fn stems(&self, cfg: &Config, set: Option<StemsCfg>) {
        let mut s = self.stems.lock().unwrap_or_else(|e| e.into_inner());
        s.1 = None; // dropping the old session stops it
        let Some(want) = set else { return };
        let src = crate::stemcfg::resolve(cfg, &want.source);
        if let Some(inp) = cfg.inputs.iter().find(|i| Some(&i.id) == src.as_ref()) {
            s.1 = Some(Session::start(crate::stemcfg::opts(inp, &want), s.0.clone(), None));
        }
    }

    fn stems_shared(&self) -> Option<(Shared, bool)> {
        let s = self.stems.lock().unwrap_or_else(|e| e.into_inner());
        Some((s.0.clone(), s.1.is_some()))
    }

    fn apply(&self, cfg: &Config, cmd: &p::Command) {
        match cmd {
            // scaffold (U2 todo): host commands bypass the graph backend
            p::Command::SetHostVolume { .. } | p::Command::SetHostMute { .. } => {}
            p::Command::SetInputGain { input, db } => {
                if let Some(id) = self.node_id(&names::strip_in(input)) {
                    pw::set_volume(id, db_to_vol(*db));
                }
            }
            p::Command::SetInputMute { input, mute } => {
                if let Some(id) = self.node_id(&names::strip_in(input)) {
                    pw::set_mute(id, *mute);
                }
            }
            p::Command::SetRoute { input, bus, .. } => {
                let Some(r) = cfg.inputs.iter().find(|i| &i.id == input).map(|i| i.route(bus)) else { return };
                if let Some(id) = self.node_id(&names::route(input, bus)) {
                    pw::set_volume(id, db_to_vol(r.level_db));
                    pw::set_mute(id, !r.on);
                }
            }
            // the flag/target travel through config.json; the server's meter pump normalizes (#93)
            p::Command::SetNormalize { .. } => {}
            // buses: never above the ceiling, including one only the node's props reveal (#35);
            // volume before any unmute, in one ordered child
            p::Command::SetBusGain { bus, db, .. } => {
                if let Some(b) = cfg.buses.iter().find(|b| &b.id == bus) {
                    if let Some((id, raop)) = self.node(&crate::engine::bus_fader_node(b)) {
                        pw::set_volume(id, db_to_vol(db.min(b.ceiling_for(raop))));
                    }
                }
            }
            p::Command::SetBusMute { bus, mute } => {
                if let Some(b) = cfg.buses.iter().find(|b| &b.id == bus) {
                    if let Some((id, raop)) = self.node(&crate::engine::bus_fader_node(b)) {
                        match &b.kind {
                            crate::config::BusKind::Hardware { .. } => pw::set_volume_mute(id, db_to_vol(b.gain_db.min(b.ceiling_for(raop))), *mute),
                            _ => pw::set_mute(id, *mute),
                        }
                    }
                }
            }
        }
    }

    fn meters(&self, cfg: &Config, want: bool) -> Option<p::Meters> {
        let mut t = self.taps.lock().unwrap_or_else(|e| e.into_inner());
        let norm = |id: &str| cfg.inputs.iter().any(|i| i.id == id && i.normalize);
        let keys: Vec<TapKey> = tap_keys(cfg).into_iter().filter(|k| want || (k.0 == "pre" && norm(&k.1))).collect();
        if keys.is_empty() {
            t.stop();
            return None;
        }
        if t.keys != keys {
            t.stop();
            t.taps = keys.iter().filter_map(|k| Some((k.0, k.1.clone(), Tap::spawn(k)?))).collect();
            // the hub's own leak watch (its stats, #91) expects these pw-record children
            crate::leak::EXPECTED_TAPS.store(t.taps.len() as u64, Ordering::Relaxed);
            t.keys = keys;
            t.linked = None;
        }
        // input taps are unconnected streams: link strip_<id> -> tap (like the GUI's OUT meter), re-checked every 2 s
        if t.linked.map(|l| l.elapsed() > Duration::from_secs(2)).unwrap_or(true) {
            t.linked = Some(Instant::now());
            if let Some(g) = self.graph() {
                for (kind, id, tap) in t.taps.iter() {
                    if *kind == "in" {
                        let s = names::strip(id);
                        if g.has(&s) && g.has(&tap.node) && !g.linked(&s, &tap.node) {
                            let (o, i) = (s.clone(), tap.node.clone());
                            std::thread::spawn(move || pw::link(&o, &i));
                        }
                    }
                }
            }
        }
        let mut m = p::Meters::default();
        for (kind, id, tap) in t.taps.iter() {
            let l = tap.cells.take(id);
            match *kind {
                "bus" => m.buses.push(l),
                "pre" => m.pre.push(l),
                _ => m.inputs.push(l),
            }
        }
        Some(m)
    }
}

/// One hub tap: (kind, id, pw-record target node and whether it is a sink's monitor). Kinds: "in" = the strip
/// after its fader (linked by hand), "pre" = what the input receives (the window's IN tap), "bus" = a bus.
type TapKey = (&'static str, String, Option<(String, bool)>);

fn tap_keys(cfg: &Config) -> Vec<TapKey> {
    let mut k = vec![];
    for i in &cfg.inputs {
        let pre = match &i.kind {
            InputKind::Virtual => (names::ch(&i.id), true),
            InputKind::Source { target } => (target.clone(), false),
        };
        k.push(("in", i.id.clone(), None));
        k.push(("pre", i.id.clone(), Some(pre)));
    }
    k.extend(cfg.buses.iter().map(|b| ("bus", b.id.clone(), Some((names::bus(&b.id), true)))));
    k
}

#[derive(Default)]
struct Taps {
    keys: Vec<TapKey>,
    taps: Vec<(&'static str, String, Tap)>,
    linked: Option<Instant>,
}

impl Taps {
    fn stop(&mut self) {
        self.taps.clear(); // Drop kills each pw-record
        self.keys.clear();
        crate::leak::EXPECTED_TAPS.store(0, Ordering::Relaxed);
    }
}

/// A pw-record child (raw f32 stereo on stdout) and what it measured since the last take.
/// Named `wlremote_*` so the GUI's leak watch (which counts `meter_*` taps) never mistakes it for its own.
struct Tap {
    child: std::process::Child,
    node: String,
    cells: Arc<Cells>,
}

/// Per-channel peaks (linear), power sum and sample count since the last take, and the newest spectrum.
#[derive(Default)]
struct Cells {
    peak: [AtomicU64; 2],
    acc: Mutex<(f64, u64)>,
    bands: Mutex<Vec<f32>>,
}

impl Cells {
    /// Raw f32 stereo until EOF.
    // ponytail: every tap runs its own FFT (16 taps ~27% of a core on the Docker rig, like the local window's);
    // compute only when a frame goes out if the hub's CPU matters
    fn read(&self, mut out: impl Read) {
        let (mut buf, mut carry, mut fft) = (vec![0u8; 8 * 1920], Vec::<u8>::new(), crate::dash::Fft::new());
        while let Ok(n) = out.read(&mut buf) {
            if n == 0 {
                break;
            }
            carry.extend_from_slice(&buf[..n]);
            let frames = carry.len() / 8;
            let (mut mx, mut sq) = ([0.0f64; 2], 0.0f64);
            for f in carry.as_chunks::<8>().0 {
                let x = [0, 4].map(|o| f32::from_le_bytes([f[o], f[o + 1], f[o + 2], f[o + 3]]));
                fft.push(x[0], x[1]);
                for c in 0..2 {
                    mx[c] = mx[c].max(x[c].abs() as f64);
                    sq += x[c] as f64 * x[c] as f64;
                }
            }
            carry.drain(..frames * 8);
            for (pk, m) in self.peak.iter().zip(mx) {
                pk.fetch_max(m.to_bits(), Ordering::Relaxed); // non-negative f64 bits sort like the values
            }
            if let Some(b) = fft.take() {
                *self.bands.lock().unwrap_or_else(|e| e.into_inner()) = b;
            }
            let mut a = self.acc.lock().unwrap_or_else(|e| e.into_inner());
            a.0 += sq;
            a.1 += 2 * frames as u64;
        }
    }

    /// The level since the last call (-90 dBFS for silence), bands as 0..=255 (none for an all-zero spectrum).
    fn take(&self, id: &str) -> p::Level {
        let db = |x: f64| if x > 0.0 { (20.0 * x.log10()).max(-90.0) } else { -90.0 };
        let lr = self.peak.each_ref().map(|pk| db(f64::from_bits(pk.swap(0f64.to_bits(), Ordering::Relaxed))) as f32);
        let mut a = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        let rms = if a.1 > 0 { (a.0 / a.1 as f64).sqrt() } else { 0.0 };
        *a = (0.0, 0);
        let bands: Vec<u8> = self.bands.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|b| (b * 255.0).round() as u8).collect();
        let bands = if bands.iter().all(|&b| b == 0) { vec![] } else { bands };
        p::Level { id: id.into(), peak_db: lr[0].max(lr[1]), rms_db: db(rms) as f32, lr: Some(lr), bands, now_db: None }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Tap {
    fn spawn((kind, id, target): &TapKey) -> Option<Tap> {
        let node = format!("wlremote_{kind}_{id}.{}", std::process::id());
        let mut props = format!("node.name={node} node.passive=true media.class=Stream/Input/Audio");
        let mut args: Vec<String> = vec![];
        match target {
            Some((t, sink)) => {
                if *sink {
                    props.push_str(" stream.capture.sink=true");
                }
                args.extend(["--target".into(), t.clone()]);
            }
            None => props.push_str(" node.autoconnect=false"),
        }
        args.extend(
            ["-P", &format!("{{ {props} }}"), "--format", "f32", "--rate", "48000", "--channels", "2", "--latency", "40ms", "--raw", "-"].map(String::from),
        );
        let mut cmd = std::process::Command::new("pw-record");
        // spawned from the server's long-lived meter thread: PDEATHSIG fires when that thread dies
        pw::die_with_parent(&mut cmd);
        let mut child = cmd.args(&args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().ok()?;
        let out = child.stdout.take()?;
        let cells = Arc::new(Cells::default());
        let c = cells.clone();
        std::thread::spawn(move || c.read(out));
        Some(Tap { child, node, cells })
    }
}

/// Fake graph: records every applied command, synthesises meters (tests and `fake-engine`, #37).
#[derive(Default)]
pub struct FakeBackend {
    /// node names the fake graph reports as AirPlay sinks by their props
    pub raop_nodes: Mutex<Vec<String>>,
    pub applied: Mutex<Vec<p::Command>>,
    pub meter_calls: AtomicU64,
    pub stopped: AtomicU64,
    pub graph: Mutex<Option<pw::GraphWire>>,
    pub bus_nodes: Mutex<HashMap<u64, String>>,
    pub pw_log: Mutex<Vec<p::PwCmd>>,
    pub stats: Mutex<Option<serde_json::Value>>,
    pub restarts: Mutex<Vec<bool>>,
    /// every stems start (Some) and stop (None), and the notes tests put in
    pub stems: Mutex<Vec<Option<StemsCfg>>>,
    pub stems_shared: Mutex<Option<Shared>>,
}

impl Backend for FakeBackend {
    fn graph_wire(&self) -> Option<pw::GraphWire> {
        self.graph.lock().unwrap().clone()
    }
    fn bus_for_node(&self, _cfg: &Config, node: u64) -> Option<String> {
        self.bus_nodes.lock().unwrap().get(&node).cloned()
    }
    fn pw(&self, cmd: &p::PwCmd) {
        self.pw_log.lock().unwrap().push(cmd.clone());
    }
    fn stats(&self, want: bool) -> Option<serde_json::Value> {
        self.stats.lock().unwrap().clone().filter(|_| want)
    }
    fn restart(&self, full: bool) {
        self.restarts.lock().unwrap().push(full);
    }
    fn stems(&self, _cfg: &Config, set: Option<StemsCfg>) {
        self.stems.lock().unwrap().push(set);
    }
    fn stems_shared(&self) -> Option<(Shared, bool)> {
        let on = matches!(self.stems.lock().unwrap().last(), Some(Some(_)));
        self.stems_shared.lock().unwrap().clone().map(|s| (s, on))
    }
    fn node_is_raop(&self, node: &str) -> bool {
        self.raop_nodes.lock().unwrap().iter().any(|n| n == node)
    }
    fn apply(&self, _cfg: &Config, cmd: &p::Command) {
        self.applied.lock().unwrap().push(cmd.clone());
    }
    fn meters(&self, cfg: &Config, want: bool) -> Option<p::Meters> {
        if !want && !cfg.inputs.iter().any(|i| i.normalize) {
            self.stopped.fetch_add(1, Ordering::SeqCst);
            return None;
        }
        let n = self.meter_calls.fetch_add(1, Ordering::SeqCst);
        let lv = |id: &str| p::Level { id: id.into(), peak_db: -6.0 - (n % 10) as f32, rms_db: -20.0, ..Default::default() };
        let ins = || cfg.inputs.iter().map(|i| lv(&i.id)).collect();
        Some(p::Meters { inputs: ins(), buses: cfg.buses.iter().map(|b| lv(&b.id)).collect(), pre: ins() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0.5 s of a 1 kHz tone as pw-record's raw f32 stereo: left at `l`, right at `r`.
    fn tone(l: f32, r: f32) -> Vec<u8> {
        (0..24000).flat_map(|i| {
            let s = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48000.0).sin();
            [l * s, r * s].into_iter().flat_map(f32::to_le_bytes)
        }).collect()
    }

    #[test]
    fn tap_level_carries_bands_peaking_at_the_tone() {
        let c = Cells::default();
        c.read(&tone(0.5, 0.05)[..]);
        let l = c.take("spotify");
        assert_eq!(l.bands.len(), crate::dash::BANDS);
        let k = (0..l.bands.len()).max_by_key(|&k| l.bands[k]).unwrap();
        let f = 25.0 * (18000.0f64 / 25.0).powf((k as f64 + 0.5) / crate::dash::BANDS as f64);
        assert!((f - 1000.0).abs() < 30.0, "loudest band {k} is at {f:.0} Hz");
    }

    #[test]
    fn tap_level_keeps_left_and_right_peaks() {
        let c = Cells::default();
        c.read(&tone(0.5, 0.05)[..]);
        let l = c.take("spotify");
        let [a, b] = l.lr.unwrap();
        assert!((a + 6.0).abs() < 0.1 && (b + 26.0).abs() < 0.1, "{a} {b}");
        assert_eq!(l.peak_db, a);
        assert_eq!(c.take("spotify").lr, Some([-90.0, -90.0]), "a take resets the peaks");
        let quiet = Cells::default();
        quiet.read(&tone(0.0, 0.0)[..]);
        assert!(quiet.take("spotify").bands.is_empty(), "silence sends no bands");
    }

    #[test]
    fn hub_taps_every_input_before_and_after_its_fader() {
        // pre = the window's IN tap (an app channel's sink monitor, or the source a device input reads)
        let keys = tap_keys(&Config::default_config());
        assert!(keys.contains(&("in", "spotify".into(), None)));
        assert!(keys.contains(&("pre", "spotify".into(), Some(("ch_spotify".into(), true)))));
        assert!(keys.contains(&("pre", "mic".into(), Some(("easyeffects_source".into(), false)))));
        assert!(keys.contains(&("bus", "a1".into(), Some(("bus_a1".into(), true)))));
    }
}

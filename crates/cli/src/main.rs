//! `dspctl`: command-line control of ALLDSP units (Sinbosen D4-3500 et al.).

use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use dspctl_client::proto::key::{Key, MemberId, OUTPUT_BASE, StructId};
use dspctl_client::proto::model::{COMMANDS, Kind, Param};
use dspctl_client::proto::setup::{Issue, Setup};
use dspctl_client::proto::value::Value;
use dspctl_client::{ConnectOptions, Event, UnitHandle};

#[derive(Parser)]
#[command(
    name = "dspctl",
    version,
    about = "Control ALLDSP-based amplifiers (Sinbosen D4-3500 et al.) over the network",
    long_about = "Control ALLDSP-based amplifiers (Sinbosen D4-3500 = ALLDSP SBD44 + D4) over Ethernet: \
discover units, read and write every DSP parameter, manage presets, and apply setup files \
(TOML presets in engineering units).\n\nRun `dspctl guide` for the full usage guide \
(written for people and automation agents) and `dspctl guide setup` for the setup-file format.",
    after_long_help = "EXAMPLES:\n  \
dspctl discover 192.168.1.0/24\n  \
dspctl -u 192.168.1.50 info\n  \
dspctl -u 192.168.1.50 get out1.peq.3\n  \
dspctl -u 192.168.1.50 set in1.gain -6\n  \
dspctl -u 192.168.1.50 set out1.hpf.freq 35\n  \
dspctl -u 192.168.1.50 setup export -o backup.toml\n  \
dspctl -u 192.168.1.50 setup apply tuned.toml --yes --store 2\n  \
dspctl -u 192.168.1.50 preset recall 2\n\n\
Paths: <channel>.<name>, <channel>.<block>.<name>, <channel>.peq.<band>.<name>, \
<output>.mixer.<input>, unit.<name>; list them with `dspctl params`.\n\
Exit status: 0 on success, non-zero on error (message on stderr)."
)]
struct Cli {
    /// Unit address (host or host:port). Not needed for `discover`.
    #[arg(short, long, env = "DSPCTL_UNIT", global = true)]
    unit: Option<String>,
    /// Never write anything.
    #[arg(long, global = true)]
    read_only: bool,
    /// Verbose logging (repeat for more).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Find units: listen for announcements and probe hosts (CIDR like 192.168.1.0/24 or IPs).
    Discover {
        #[arg(default_value = "")]
        hosts: Vec<String>,
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
    },
    /// Show identity, firmware, user level and status.
    Info,
    /// List all parameters of the model (ids, keys, ranges).
    Params {
        /// Only this channel: in1..in4, out1..out4, or "unit".
        channel: Option<String>,
    },
    /// Read values. Selectors: `in1.gain`, `out2.peq.3.freq`, `out2.peq.3`, `out2`, `unit.name`, or `all`.
    Get { selectors: Vec<String> },
    /// Write a value in engineering units: `dspctl set in1.gain -6` / `out1.peq.2.type "Low shelf"`.
    Set {
        selector: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Dump every parameter as JSON.
    Dump {
        #[arg(long)]
        presets: bool,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Write every value from a dump file (validated, clamped).
    Restore {
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Preset operations.
    Preset {
        #[command(subcommand)]
        op: PresetOp,
    },
    /// Send a command: standby, wake, locate.
    Command { name: String },
    /// Log in with a password.
    Login { password: String },
    /// Show live meters.
    Meters {
        #[arg(long, default_value_t = 0.0)]
        seconds: f64,
    },
    /// Follow value changes.
    Watch,
    /// Print the usage guide (`guide setup`: setup-file reference).
    Guide {
        /// Topic: omit for the CLI guide, `setup` for setup files.
        topic: Option<String>,
    },
    /// Write the man page (roff) to stdout.
    #[command(hide = true)]
    Manpage,
    /// Write shell completions to stdout (bash, zsh, fish, elvish, powershell).
    Completions { shell: clap_complete::Shell },
    /// Setup files (TOML, engineering units): template, export, validate, diff, apply.
    Setup {
        #[command(subcommand)]
        op: SetupOp,
    },
    /// The unit's own defaults (its empty preset), which complete setup files
    /// reset unlisted parameters to. Learned from the unit once per model and
    /// firmware and cached.
    Defaults {
        #[command(subcommand)]
        op: DefaultsOp,
    },
}

#[derive(Subcommand)]
enum DefaultsOp {
    /// Show whether this unit's defaults are known and where they are cached.
    Show,
    /// Learn them: loads the unit's empty preset (changes the live sound until
    /// a preset is recalled or a setup applied; stored presets are untouched).
    Learn {
        /// Required: confirms the live sound may change.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum SetupOp {
    /// Print a complete setup with model defaults (no unit needed).
    Template {
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Check a setup file offline: unknown parameters, wrong types, clamped values.
    Validate { file: PathBuf },
    /// Read the unit and write its current setup.
    Export {
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Name stored in [meta].
        #[arg(long)]
        name: Option<String>,
    },
    /// Show which parameters differ from the unit (unlisted ones count as defaults).
    Diff { file: PathBuf },
    /// Make the unit match the file. Channel parameters the file does not list
    /// are reset to the unit's own defaults (learned on first use: the unit
    /// loads its empty preset first) unless the file has [meta] mode =
    /// "partial". Only values that differ are written.
    Apply {
        file: PathBuf,
        /// Actually write (without it, only the plan is shown).
        #[arg(long)]
        yes: bool,
        /// Write even if the file has unknown parameters or type errors (they are skipped).
        #[arg(long)]
        force: bool,
        /// After writing, store into this preset slot (1-100).
        #[arg(long)]
        store: Option<u8>,
        /// Preset name for --store (default: [meta] name).
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum PresetOp {
    /// List preset slot names.
    List,
    /// Recall preset N.
    Recall { n: u8 },
    /// Show the power-on preset, or set it: 1-100, or `last` for "last setting".
    Startup { n: Option<String> },
    /// Store current settings into slot N.
    Store {
        n: u8,
        #[arg(long)]
        name: Option<String>,
    },
}

fn parse_addr(s: &str) -> Result<SocketAddr> {
    let with_port = if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:{}", dspctl_client::proto::CONTROL_PORT)
    };
    with_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow!("cannot resolve {s}"))
}

fn channel_from(s: &str) -> Result<u8> {
    let s = s.to_ascii_lowercase();
    if let Some(n) = s.strip_prefix("in") {
        let n: u8 = n.parse()?;
        if (1..=4).contains(&n) {
            return Ok(n - 1);
        }
    }
    if let Some(n) = s.strip_prefix("out") {
        let n: u8 = n.parse()?;
        if (1..=4).contains(&n) {
            return Ok(OUTPUT_BASE + n - 1);
        }
    }
    bail!("unknown channel {s} (use in1..in4, out1..out4, unit)")
}

/// Selector text for a parameter: the setup-file path (`out1.peq.3.freq`),
/// or the id for read-only globals (`unit.sw_version`).
fn selector_of(p: &Param, _global: bool) -> String {
    dspctl_client::proto::setup::param_path(p).unwrap_or_else(|| p.def.id.to_string())
}

fn all_params(h: &UnitHandle) -> Vec<(String, Param)> {
    let m = h.model();
    let mut v: Vec<(String, Param)> = m
        .global_params()
        .into_iter()
        .map(|p| (selector_of(&p, true), p))
        .collect();
    for ch in m.channels() {
        v.extend(
            m.channel_params(ch)
                .into_iter()
                .map(|p| (selector_of(&p, false), p)),
        );
    }
    v
}

fn resolve(h: &UnitHandle, sel: &str) -> Result<Vec<(String, Param)>> {
    let all = all_params(h);
    if sel == "all" {
        return Ok(all);
    }
    let exact: Vec<_> = all.iter().filter(|(s, _)| s == sel).cloned().collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    // Prefix match: `in1` or `out2.peq`.
    let pre: Vec<_> = all
        .into_iter()
        .filter(|(s, _)| s.starts_with(&format!("{sel}.")))
        .collect();
    if pre.is_empty() {
        bail!("no parameter matches {sel:?} (see `dspctl params`)");
    }
    Ok(pre)
}

fn show(p: &Param, v: Option<&Value>) -> String {
    match v {
        None => "?".into(),
        Some(Value::Str(s)) => format!("{:?}", s.trim_end()),
        Some(Value::Int(i)) => p.def.display(*i),
    }
}

fn parse_value(p: &Param, text: &str) -> Result<Value> {
    Ok(match p.def.kind {
        Kind::Text(_) => Value::Str(text.to_string()),
        Kind::Bool => Value::Int(match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" => 1,
            "0" | "off" | "false" | "no" => 0,
            _ => bail!("expected on/off"),
        }),
        Kind::Enum(opts) => {
            let t = text.to_ascii_lowercase();
            let raw = opts
                .iter()
                .find(|(_, n)| n.to_ascii_lowercase() == t)
                .map(|(v, _)| *v)
                .or_else(|| text.parse().ok())
                .ok_or_else(|| {
                    anyhow!(
                        "one of: {}",
                        opts.iter().map(|(_, n)| *n).collect::<Vec<_>>().join(", ")
                    )
                })?;
            Value::Int(raw)
        }
        Kind::Number { .. } => {
            let t = text.trim_end_matches(|c: char| c.is_alphabetic() || c == ' ' || c == ':');
            let eng: f64 = t.parse().with_context(|| format!("not a number: {text}"))?;
            Value::Int(p.def.to_raw(eng))
        }
        Kind::ReadOnly | Kind::Command => bail!("{} is not writable here", p.def.id),
    })
}

async fn connect(cli: &Cli) -> Result<UnitHandle> {
    let unit = cli
        .unit
        .as_deref()
        .ok_or_else(|| anyhow!("--unit <host> is required (or DSPCTL_UNIT)"))?;
    let addr = parse_addr(unit)?;
    let opts = ConnectOptions {
        read_only: cli.read_only,
        ..Default::default()
    };
    let h = dspctl_client::connect(addr, None, opts)
        .await
        .with_context(|| format!("connecting to {addr}"))?;
    Ok(h)
}

async fn read_and_wait(h: &UnitHandle, keys: &[Key]) -> Result<()> {
    let mut rx = h.subscribe();
    let want: std::collections::BTreeSet<Key> = keys.iter().copied().collect();
    let mut got = std::collections::BTreeSet::new();
    h.read(keys);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10 + keys.len() as u64 / 3);
    while got.len() < want.len() {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(Event::Value(k, _))) if want.contains(&k) => {
                got.insert(k);
            }
            Ok(Ok(_)) => {}
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(_)) => bail!("session closed"),
            Err(_) => {
                // Values may already have been cached before we subscribed.
                let st = h.state();
                if want.iter().all(|k| st.values.contains_key(k)) {
                    break;
                }
                bail!("timeout: {} of {} values read", got.len(), want.len())
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let filter = match cli.verbose {
        0 => "warn",
        1 => "info,dspctl_client=debug",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| filter.into()))
        .with_writer(std::io::stderr)
        .init();

    match &cli.cmd {
        Cmd::Discover { hosts, seconds } => {
            let mut probe = Vec::new();
            for h in hosts.iter().filter(|h| !h.is_empty()) {
                if h.contains('/') {
                    let hs = dspctl_client::subnet_hosts(h);
                    if hs.is_empty() {
                        bail!("invalid subnet {h} (use e.g. 192.168.1.0/24)");
                    }
                    probe.extend(hs);
                } else {
                    probe.push(parse_addr(h)?);
                }
            }
            if probe.is_empty() {
                // No hosts given: probe the hosts the OS already knows (finds
                // units on link-local networks) besides listening.
                probe.extend(dspctl_client::neighbor_hosts());
            }
            let found = dspctl_client::discover(&probe, Duration::from_secs_f64(*seconds)).await?;
            if found.is_empty() {
                println!("no units found");
            }
            for d in found {
                let a = &d.announcement;
                println!(
                    "{:<21} {}  skin {}  serial {}  {}",
                    d.addr,
                    a.mac,
                    a.skin_id(),
                    a.serial,
                    d.model.map(|m| m.name).unwrap_or("(unsupported model)")
                );
            }
        }
        Cmd::Params { channel } => {
            // Static listing; no connection needed.
            let m = &dspctl_client::proto::model::SBD44_D4;
            let mut list: Vec<(String, Param)> = Vec::new();
            match channel.as_deref() {
                Some("unit" | "global") => list.extend(
                    m.global_params()
                        .into_iter()
                        .map(|p| (selector_of(&p, true), p)),
                ),
                Some(c) => list.extend(
                    m.channel_params(channel_from(c)?)
                        .into_iter()
                        .map(|p| (selector_of(&p, false), p)),
                ),
                None => {
                    list.extend(
                        m.global_params()
                            .into_iter()
                            .map(|p| (selector_of(&p, true), p)),
                    );
                    for ch in m.channels() {
                        list.extend(
                            m.channel_params(ch)
                                .into_iter()
                                .map(|p| (selector_of(&p, false), p)),
                        );
                    }
                }
            }
            for (sel, p) in list {
                let range = match p.def.kind {
                    Kind::Number { min, max, .. } => {
                        format!("{} .. {}", p.def.display(min), p.def.display(max))
                    }
                    Kind::Enum(o) => o.iter().map(|(_, n)| *n).collect::<Vec<_>>().join(" | "),
                    Kind::Bool => "on | off".into(),
                    Kind::Text(n) => format!("text({n})"),
                    Kind::ReadOnly => "read-only".into(),
                    Kind::Command => "command".into(),
                };
                println!(
                    "{sel:<28} {:<22} {:?}  {range}",
                    p.key.to_string(),
                    p.layer()
                );
            }
        }
        Cmd::Info => {
            let h = connect(&cli).await?;
            let globals = h.model().global_params();
            let keys: Vec<Key> = globals.iter().map(|p| p.key).collect();
            read_and_wait(&h, &keys).await?;
            let st = h.state();
            let a = h.announcement();
            println!("address      {}", h.addr());
            println!("mac          {}", a.mac);
            println!("serial       {}", a.serial);
            println!("skin         {}", a.skin_id());
            println!("model        {}", h.model().name);
            for p in globals {
                let v = st.get(&p.key);
                let text = match (p.def.id, v) {
                    ("unit.sw_version", Some(Value::Int(i))) => {
                        format!("{}.{}.{}", (i >> 16) & 255, (i >> 8) & 255, i & 255)
                    }
                    ("unit.user", Some(Value::Int(i))) => {
                        dspctl_client::proto::key::user::name(*i as u32).to_string()
                    }
                    ("unit.status" | "unit.access", Some(Value::Int(i))) => format!("0x{i:08x}"),
                    ("unit.ip" | "unit.subnet", Some(Value::Int(i))) => {
                        std::net::Ipv4Addr::from(*i as u32).to_string()
                    }
                    _ => show(&p, v),
                };
                println!(
                    "{:<12} {text}",
                    p.def
                        .id
                        .trim_start_matches("unit.")
                        .trim_start_matches("preset.")
                );
            }
            h.close().await;
        }
        Cmd::Get { selectors } => {
            let h = connect(&cli).await?;
            let mut items = Vec::new();
            for s in selectors {
                items.extend(resolve(&h, s)?);
            }
            let keys: Vec<Key> = items.iter().map(|(_, p)| p.key).collect();
            read_and_wait(&h, &keys).await?;
            let st = h.state();
            for (sel, p) in items {
                println!("{sel:<28} {}", show(&p, st.get(&p.key)));
            }
            h.close().await;
        }
        Cmd::Set { selector, value } => {
            let h = connect(&cli).await?;
            let items = resolve(&h, selector)?;
            if items.len() != 1 {
                bail!("{selector} matches {} parameters; be specific", items.len());
            }
            let (sel, p) = &items[0];
            let v = parse_value(p, value)?;
            let echoed = h.set_confirmed(p.key, v).await?;
            println!("{sel:<28} {}", show(p, Some(&echoed)));
            h.close().await;
        }
        Cmd::Dump { presets, output } => {
            let h = connect(&cli).await?;
            let mut rx = h.subscribe();
            h.read_all(*presets);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Ok(Event::SyncComplete)) => break,
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                    Ok(Err(_)) => bail!("session closed"),
                    Err(_) => bail!("timeout during full read"),
                }
            }
            let st = h.state();
            let mut map = serde_json::Map::new();
            for (sel, p) in all_params(&h) {
                if let Some(v) = st.get(&p.key) {
                    map.insert(sel, serde_json::to_value(v)?);
                }
            }
            if *presets {
                for k in h.model().preset_name_keys() {
                    if let Some(v) = st.get(&k) {
                        map.insert(
                            format!("preset.{}.name", k.channel),
                            serde_json::to_value(v)?,
                        );
                    }
                }
            }
            let doc = serde_json::json!({
                "dspctl_dump": 1,
                "model": h.model().name,
                "mac": h.announcement().mac,
                "values_raw": map,
            });
            let text = serde_json::to_string_pretty(&doc)?;
            match output {
                Some(p) => std::fs::write(p, text)?,
                None => println!("{text}"),
            }
            h.close().await;
        }
        Cmd::Restore { file, yes } => {
            let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(file)?)?;
            let values = doc
                .get("values_raw")
                .and_then(|v| v.as_object())
                .ok_or_else(|| anyhow!("not a dspctl dump"))?;
            let h = connect(&cli).await?;
            let all = all_params(&h);
            let mut writes = Vec::new();
            for (sel, p) in &all {
                if matches!(p.def.kind, Kind::ReadOnly | Kind::Command) {
                    continue;
                }
                if let Some(v) = values.get(sel) {
                    let v: Value = serde_json::from_value(v.clone())?;
                    writes.push((sel.clone(), p.key, v));
                }
            }
            println!("{} values to write to {}", writes.len(), h.addr());
            if !yes {
                bail!("re-run with --yes to write");
            }
            let mut failed = 0;
            for (sel, k, v) in writes {
                if let Err(e) = h.set(k, v) {
                    eprintln!("skip {sel}: {e}");
                    failed += 1;
                }
            }
            // Let the queue drain.
            tokio::time::sleep(Duration::from_secs(3)).await;
            println!("done ({failed} skipped)");
            h.close().await;
        }
        Cmd::Preset { op } => {
            let h = connect(&cli).await?;
            match op {
                PresetOp::List => {
                    let keys = h.model().preset_name_keys();
                    read_and_wait(&h, &keys).await?;
                    let st = h.state();
                    for k in keys {
                        let name = st.text(&k).unwrap_or("?").trim_end();
                        if !name.is_empty() && name != "Empty" && name != "Empty Preset" {
                            println!("{:>3}  {name}", k.channel);
                        }
                    }
                }
                PresetOp::Startup { n } => {
                    let k = dspctl_client::session::STARTUP_PRESET;
                    read_and_wait(&h, &[k]).await?;
                    let cur = h
                        .state()
                        .int(&k)
                        .ok_or_else(|| anyhow!("startup preset not read"))?;
                    let show = |v: i64| match v & 0xFF {
                        252 => "last setting".to_string(),
                        s => format!("preset {s}"),
                    };
                    if let Some(n) = n {
                        let slot: i64 = match n.as_str() {
                            "last" => 252,
                            _ => n
                                .parse::<i64>()
                                .ok()
                                .filter(|v| (1..=100).contains(v))
                                .ok_or_else(|| anyhow!("use 1-100 or `last`"))?,
                        };
                        let new = (cur & !0xFF) | slot;
                        let echoed = h.set_confirmed(k, Value::Int(new)).await?;
                        println!(
                            "startup: {} (was {})",
                            show(echoed.as_int().unwrap_or(new)),
                            show(cur)
                        );
                    } else {
                        println!(
                            "startup: {} ({} read-only presets)",
                            show(cur),
                            (cur >> 8) & 0xFF
                        );
                    }
                }
                PresetOp::Recall { n } => {
                    h.recall_preset(*n).await?;
                    println!("recalled preset {n}");
                }
                PresetOp::Store { n, name } => {
                    h.store_preset(*n, name.as_deref()).await?;
                    println!("stored preset {n}");
                }
            }
            h.close().await;
        }
        Cmd::Command { name } => {
            let n = name.to_ascii_lowercase();
            let code = COMMANDS
                .iter()
                .find(|(_, label)| {
                    label.to_ascii_lowercase() == n || label.to_ascii_lowercase().starts_with(&n)
                })
                .map(|(c, _)| *c)
                .or(match n.as_str() {
                    "wake" => Some(dspctl_client::proto::key::command::EXIT_STANDBY),
                    _ => None,
                })
                .ok_or_else(|| anyhow!("commands: standby, wake, locate"))?;
            if code == dspctl_client::proto::key::command::SAVE_PRESET
                || code == dspctl_client::proto::key::command::LOAD_PRESET
                || code == dspctl_client::proto::key::command::ACTIVATE_NEW_NETWORK_SETTINGS
            {
                bail!("use `dspctl preset` for presets; network changes are GUI-only");
            }
            let h = connect(&cli).await?;
            h.command(code).await?;
            println!("ok");
            h.close().await;
        }
        Cmd::Login { password } => {
            let h = connect(&cli).await?;
            h.login(password).await?;
            let k = Key::new(StructId::GLOBAL, MemberId::CURRENT_USER, 0, 0);
            tokio::time::sleep(Duration::from_millis(800)).await;
            read_and_wait(&h, &[k]).await?;
            let u = h.state().int(&k).unwrap_or(-1);
            println!(
                "user level: {}",
                dspctl_client::proto::key::user::name(u as u32)
            );
            h.close().await;
        }
        Cmd::Meters { seconds } => {
            let h = connect(&cli).await?;
            h.want_meters(true);
            let mut rx = h.subscribe();
            let end = (*seconds > 0.0)
                .then(|| tokio::time::Instant::now() + Duration::from_secs_f64(*seconds));
            loop {
                let ev = match end {
                    Some(t) => match tokio::time::timeout_at(t, rx.recv()).await {
                        Ok(e) => e,
                        Err(_) => break,
                    },
                    None => rx.recv().await,
                };
                match ev {
                    Ok(Event::Meters(m)) => {
                        let f = |v: &[i8]| {
                            v.iter()
                                .map(|x| format!("{x:>5}"))
                                .collect::<Vec<_>>()
                                .join("")
                        };
                        print!(
                            "\rin {} | out {} | gr in {} | gr out {} | {}°C   ",
                            f(&m.vu_in),
                            f(&m.vu_out),
                            f(&m.gr_in),
                            f(&m.gr_out),
                            m.temperature.map(|t| t.to_string()).unwrap_or("-".into())
                        );
                        if !m.out_voltage.is_empty() {
                            let va: Vec<String> = m
                                .out_voltage
                                .iter()
                                .zip(&m.out_current)
                                .map(|(v, i)| format!("{v:.1}V/{i:.1}A"))
                                .collect();
                            print!("| amp {}   ", va.join(" "));
                        }
                        use std::io::Write;
                        std::io::stdout().flush().ok();
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
            println!();
            h.close().await;
        }
        Cmd::Setup { op } => setup_cmd(&cli, op).await?,
        Cmd::Defaults { op } => {
            let dir = dspctl_client::defaults::cache_dir();
            let h = connect(&cli).await?;
            let build = dspctl_client::defaults::firmware_build(&h).await?;
            let file = dspctl_client::defaults::cache_file(&dir, h.model(), build);
            match op {
                DefaultsOp::Show => match dspctl_client::defaults::cached(&h, &dir).await? {
                    Some(s) => println!("known: {} values, {}", s.values.len(), file.display()),
                    None => println!(
                        "not learned yet for this model and firmware (build {build}); \
                             `dspctl defaults learn --yes`, or the first complete `setup apply --yes`, learns them"
                    ),
                },
                DefaultsOp::Learn { yes } => {
                    if !yes {
                        h.close().await;
                        bail!(
                            "learning loads the unit's empty preset (the sound changes); pass --yes"
                        );
                    }
                    let s = dspctl_client::defaults::learn(&h, &dir).await?;
                    println!("learned {} values -> {}", s.values.len(), file.display());
                    println!(
                        "the unit now runs its empty preset: recall a preset or apply a setup"
                    );
                }
            }
            h.close().await;
        }
        Cmd::Guide { topic } => match topic.as_deref() {
            None | Some("cli") => print!("{}", include_str!("../../../docs/cli-guide.md")),
            Some("setup") => print!("{}", include_str!("../../../docs/setup-files.md")),
            Some(t) => bail!("unknown topic {t:?}; topics: cli, setup"),
        },
        Cmd::Manpage => {
            let man = clap_mangen::Man::new(<Cli as clap::CommandFactory>::command());
            man.render(&mut std::io::stdout())?;
        }
        Cmd::Completions { shell } => {
            let mut cmd = <Cli as clap::CommandFactory>::command();
            clap_complete::generate(*shell, &mut cmd, "dspctl", &mut std::io::stdout());
        }
        Cmd::Watch => {
            let h = connect(&cli).await?;
            let mut rx = h.subscribe();
            let model = h.model();
            loop {
                match rx.recv().await {
                    Ok(Event::Value(k, v)) => {
                        let text = model
                            .param(&k)
                            .map(|p| show(&p, Some(&v)))
                            .unwrap_or_else(|| v.to_string());
                        println!("{k} = {text}");
                    }
                    Ok(Event::Connection(s)) => println!("connection: {s:?}"),
                    Ok(Event::WriteMismatch { key, sent, echoed }) => {
                        println!("{key}: sent {sent}, unit has {echoed}")
                    }
                    Ok(Event::WriteFailed(k)) => println!("{k}: write failed"),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

fn write_text(output: &Option<PathBuf>, text: &str) -> Result<()> {
    match output {
        Some(p) => {
            std::fs::write(p, text)?;
            eprintln!("wrote {}", p.display());
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn load_setup(file: &PathBuf) -> Result<Setup> {
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    Setup::from_toml(&text).map_err(|e| anyhow!("{}: {e}", file.display()))
}

/// Print issues; returns true if any is fatal (unknown path or wrong type).
fn report_issues(issues: &[Issue]) -> bool {
    let mut fatal = false;
    for i in issues {
        let kind = match i {
            Issue::Clamped { .. } | Issue::Rounded { .. } | Issue::Adjusted { .. } => "warning",
            _ => {
                fatal = true;
                "error"
            }
        };
        eprintln!("{kind}: {i}");
    }
    fatal
}

const DEFAULTS_UNKNOWN: &str = "this unit's own defaults are not known yet, so the resets of a complete \
setup cannot be shown. `dspctl defaults learn --yes` learns them (loads the unit's empty preset; the sound \
changes until you apply or recall), and so does `setup apply --yes`. Or set [meta] mode = \"partial\".";

async fn setup_cmd(cli: &Cli, op: &SetupOp) -> Result<()> {
    let model = &dspctl_client::proto::model::SBD44_D4;
    match op {
        SetupOp::Template { output } => write_text(output, &Setup::defaults(model).to_toml(model)),
        SetupOp::Validate { file } => {
            let setup = load_setup(file)?;
            let (writes, issues) = setup.resolve(model);
            let fatal = report_issues(&issues);
            println!(
                "{} parameters ok, {} issues; {}",
                writes.len(),
                issues.len(),
                if setup.partial {
                    "partial: only these are written"
                } else {
                    "complete: everything else is reset to the unit's own defaults when applied"
                }
            );
            if fatal {
                bail!("setup has errors");
            }
            Ok(())
        }
        SetupOp::Export { output, name } => {
            let h = connect(cli).await?;
            full_read(&h).await?;
            let st = h.state();
            let current = st
                .text(&Key::new(
                    StructId::PRESET_GLOBAL,
                    MemberId::SHORT_NAME,
                    0,
                    0,
                ))
                .map(|s| s.trim().to_string());
            let setup = Setup::from_values(h.model(), &st.values, name.clone().or(current));
            write_text(output, &setup.to_toml(h.model()))?;
            h.close().await;
            Ok(())
        }
        SetupOp::Diff { file } => {
            let setup = load_setup(file)?;
            let h = connect(cli).await?;
            let (mut writes, issues) = setup.resolve(h.model());
            if report_issues(&issues) {
                h.close().await;
                bail!("setup has errors");
            }
            if !setup.partial {
                let dir = dspctl_client::defaults::cache_dir();
                match dspctl_client::defaults::cached(&h, &dir).await? {
                    Some(d) => setup.fill_defaults(h.model(), &d, &mut writes),
                    None => {
                        h.close().await;
                        bail!("{DEFAULTS_UNKNOWN}");
                    }
                }
            }
            let keys: Vec<Key> = writes.iter().map(|w| w.param.key).collect();
            read_and_wait(&h, &keys).await?;
            let st = h.state();
            let mut n = 0;
            for w in &writes {
                let cur = st.get(&w.param.key);
                if cur != Some(&w.value) {
                    n += 1;
                    println!(
                        "{:<28} {} -> {}{}",
                        w.path,
                        show(&w.param, cur),
                        show(&w.param, Some(&w.value)),
                        if w.default { "  (default)" } else { "" }
                    );
                }
            }
            println!("{n} of {} differ", writes.len());
            h.close().await;
            Ok(())
        }
        SetupOp::Apply {
            file,
            yes,
            force,
            store,
            name,
        } => {
            let setup = load_setup(file)?;
            let h = connect(cli).await?;
            let (mut writes, issues) = setup.resolve(h.model());
            let wrong_model = issues.iter().any(|i| matches!(i, Issue::WrongModel { .. }));
            if report_issues(&issues) && (!force || wrong_model) {
                h.close().await;
                bail!("setup has errors; fix them or pass --force to skip those entries");
            }
            if !setup.partial {
                let dir = dspctl_client::defaults::cache_dir();
                // Learning loads the empty preset; only when actually applying.
                match dspctl_client::defaults::get(&h, &dir, *yes).await? {
                    Some(d) => setup.fill_defaults(h.model(), &d, &mut writes),
                    None => {
                        h.close().await;
                        bail!("{DEFAULTS_UNKNOWN}");
                    }
                }
            }
            let keys: Vec<Key> = writes.iter().map(|w| w.param.key).collect();
            read_and_wait(&h, &keys).await?;
            let st = h.state();
            let changes: Vec<&dspctl_client::proto::setup::Write> = writes
                .iter()
                .filter(|w| st.get(&w.param.key) != Some(&w.value))
                .collect();
            for w in &changes {
                println!(
                    "{:<28} {} -> {}{}",
                    w.path,
                    show(&w.param, st.get(&w.param.key)),
                    show(&w.param, Some(&w.value)),
                    if w.default { "  (default)" } else { "" }
                );
            }
            let resets = changes.iter().filter(|w| w.default).count();
            println!(
                "{} of {} parameters change ({resets} not in the file, reset to default)",
                changes.len(),
                writes.len()
            );
            if !yes {
                println!("dry run; pass --yes to write");
                h.close().await;
                return Ok(());
            }
            let mut rx = h.subscribe();
            // Links first and confirmed before anything else: a linked pair
            // copies every write onto the partner channel.
            type W<'a> = &'a &'a dspctl_client::proto::setup::Write;
            let (links, rest): (Vec<W>, Vec<W>) =
                changes.iter().partition(|w| w.path.ends_with(".link"));
            for w in &links {
                h.set_confirmed(w.param.key, w.value.clone())
                    .await
                    .with_context(|| w.path.clone())?;
            }
            for w in &rest {
                h.set(w.param.key, w.value.clone())
                    .with_context(|| w.path.clone())?;
            }
            let want: std::collections::BTreeMap<Key, Value> = changes
                .iter()
                .map(|w| (w.param.key, w.value.clone()))
                .collect();
            let mut problems = Vec::new();
            let deadline =
                tokio::time::Instant::now() + Duration::from_secs(20 + want.len() as u64 / 10);
            loop {
                let st = h.state();
                let pending = want
                    .iter()
                    .filter(|(k, v)| {
                        st.get(k) != Some(v) && !problems.iter().any(|(pk, _)| pk == *k)
                    })
                    .count();
                if pending == 0 {
                    break;
                }
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Ok(Event::WriteMismatch { key, echoed, .. })) => {
                        problems.push((key, format!("unit applied {echoed}")))
                    }
                    Ok(Ok(Event::WriteFailed(key))) => problems.push((key, "not confirmed".into())),
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                    Ok(Err(_)) => bail!("session closed"),
                    Err(_) => bail!("timeout: {pending} writes unconfirmed"),
                }
            }
            for (k, why) in &problems {
                let path = changes
                    .iter()
                    .find(|w| w.param.key == *k)
                    .map(|w| w.path.as_str())
                    .unwrap_or("?");
                eprintln!("warning: {path}: {why}");
            }
            println!(
                "applied {} values ({} with problems)",
                changes.len() - problems.len(),
                problems.len()
            );
            if let Some(n) = store {
                let pname = name
                    .clone()
                    .or(setup.name.clone())
                    .filter(|s| !s.is_empty());
                h.store_preset(*n, pname.as_deref()).await?;
                println!(
                    "stored as preset {n}{}",
                    pname.map(|p| format!(" ({p})")).unwrap_or_default()
                );
            }
            h.close().await;
            Ok(())
        }
    }
}

async fn full_read(h: &UnitHandle) -> Result<()> {
    let mut rx = h.subscribe();
    h.read_all(false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(Event::SyncComplete)) => return Ok(()),
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(_)) => bail!("session closed"),
            Err(_) => bail!("timeout during full read"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_client::proto::model::SBD44_D4;

    #[test]
    fn selectors_are_unique() {
        let mut all: Vec<String> = SBD44_D4
            .global_params()
            .iter()
            .map(|p| selector_of(p, true))
            .collect();
        for ch in SBD44_D4.channels() {
            all.extend(
                SBD44_D4
                    .channel_params(ch)
                    .iter()
                    .map(|p| selector_of(p, false)),
            );
        }
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n);
        assert!(all.contains(&"out1.peq.10.freq".to_string()));
        assert!(all.contains(&"in1.peq.15.freq".to_string()));
        assert!(all.contains(&"out2.mixer.in4".to_string()));
        assert!(all.contains(&"in3.blc.4.threshold".to_string()));
        assert!(all.contains(&"unit.sw_version".to_string()));
    }

    #[test]
    fn value_parsing() {
        let p = SBD44_D4
            .channel_params(0)
            .into_iter()
            .find(|p| p.def.id == "gain")
            .unwrap();
        assert_eq!(parse_value(&p, "-6.5").unwrap(), Value::Int(-650));
        assert_eq!(parse_value(&p, "-6.5dB").unwrap(), Value::Int(-650));
        assert_eq!(parse_value(&p, "99").unwrap(), Value::Int(1200)); // clamped
        let t = SBD44_D4
            .channel_params(0)
            .into_iter()
            .find(|p| p.def.id == "peq.type")
            .unwrap();
        assert_eq!(parse_value(&t, "low shelf").unwrap(), Value::Int(131));
    }
}

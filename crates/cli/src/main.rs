//! `dspctl`: command-line control of ALLDSP units (Sinbosen D4-3500 et al.).

use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use dspctl_client::proto::key::{Key, MemberId, StructId, OUTPUT_BASE};
use dspctl_client::proto::model::{Kind, Param, COMMANDS};
use dspctl_client::proto::value::Value;
use dspctl_client::{ConnectOptions, Event, UnitHandle};

#[derive(Parser)]
#[command(name = "dspctl", version, about = "Control ALLDSP-based amplifiers over the network")]
struct Cli {
    /// Unit address (host or host:port). Not needed for `discover`.
    #[arg(short, long, env = "DSPCTL_UNIT", global = true)]
    unit: Option<String>,
    /// Allow writes to the speaker layer (output crossover/EQ/limiter/delay/polarity).
    #[arg(long, global = true)]
    installer: bool,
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
        /// Only this channel: in1..in4, out1..out4, or "global".
        channel: Option<String>,
    },
    /// Read values. Selectors: `in1.gain`, `out2.peq.freq.3`, `global.unit.name`, or `all`.
    Get { selectors: Vec<String> },
    /// Write a value in engineering units: `dspctl set in1.gain -6` / `out1.peq.type.2 "Low shelf"`.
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
}

#[derive(Subcommand)]
enum PresetOp {
    /// List preset slot names.
    List,
    /// Recall preset N.
    Recall { n: u8 },
    /// Store current settings into slot N.
    Store {
        n: u8,
        #[arg(long)]
        name: Option<String>,
    },
}

fn parse_addr(s: &str) -> Result<SocketAddr> {
    let with_port = if s.contains(':') { s.to_string() } else { format!("{s}:{}", dspctl_client::proto::CONTROL_PORT) };
    with_port.to_socket_addrs()?.next().ok_or_else(|| anyhow!("cannot resolve {s}"))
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
    bail!("unknown channel {s} (use in1..in4, out1..out4, global)")
}

fn channel_name(ch: u8) -> String {
    if ch >= OUTPUT_BASE { format!("out{}", ch - OUTPUT_BASE + 1) } else { format!("in{}", ch + 1) }
}

/// Selector text for a parameter, e.g. `out1.peq.freq.3` (bands 1-based).
fn selector_of(p: &Param, global: bool) -> String {
    if global {
        return format!("global.{}", p.def.id);
    }
    let multi = matches!(p.def.id.split('.').next(), Some("peq" | "blc")) || p.def.id == "mixer";
    let base = format!("{}.{}", channel_name(p.key.channel), p.def.id);
    if multi {
        let n = match p.def.id.split('.').next() {
            Some("blc") if p.def.struct_id == StructId::PEQ => p.key.index - 15 + 1,
            Some("blc") => p.key.index,
            Some("mixer") => p.key.index + 1,
            _ => p.key.index + 1,
        };
        format!("{base}.{n}")
    } else {
        base
    }
}

fn all_params(h: &UnitHandle) -> Vec<(String, Param)> {
    let m = h.model();
    let mut v: Vec<(String, Param)> = m.global_params().into_iter().map(|p| (selector_of(&p, true), p)).collect();
    for ch in m.channels() {
        v.extend(m.channel_params(ch).into_iter().map(|p| (selector_of(&p, false), p)));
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
    let pre: Vec<_> = all.into_iter().filter(|(s, _)| s.starts_with(&format!("{sel}."))).collect();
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
                .ok_or_else(|| anyhow!("one of: {}", opts.iter().map(|(_, n)| *n).collect::<Vec<_>>().join(", ")))?;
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
    let unit = cli.unit.as_deref().ok_or_else(|| anyhow!("--unit <host> is required (or DSPCTL_UNIT)"))?;
    let addr = parse_addr(unit)?;
    let opts = ConnectOptions { installer_mode: cli.installer, read_only: cli.read_only, ..Default::default() };
    let h = dspctl_client::connect(addr, None, opts).await.with_context(|| format!("connecting to {addr}"))?;
    Ok(h)
}

async fn read_and_wait(h: &UnitHandle, keys: &[Key]) -> Result<()> {
    let mut rx = h.subscribe();
    let want: std::collections::BTreeSet<Key> = keys.iter().copied().collect();
    let mut got = std::collections::BTreeSet::new();
    h.read(keys);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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
    tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| filter.into())).with_writer(std::io::stderr).init();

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
                Some("global") => list.extend(m.global_params().into_iter().map(|p| (selector_of(&p, true), p))),
                Some(c) => list.extend(m.channel_params(channel_from(c)?).into_iter().map(|p| (selector_of(&p, false), p))),
                None => {
                    list.extend(m.global_params().into_iter().map(|p| (selector_of(&p, true), p)));
                    for ch in m.channels() {
                        list.extend(m.channel_params(ch).into_iter().map(|p| (selector_of(&p, false), p)));
                    }
                }
            }
            for (sel, p) in list {
                let range = match p.def.kind {
                    Kind::Number { min, max, .. } => format!("{} .. {}", p.def.display(min), p.def.display(max)),
                    Kind::Enum(o) => o.iter().map(|(_, n)| *n).collect::<Vec<_>>().join(" | "),
                    Kind::Bool => "on | off".into(),
                    Kind::Text(n) => format!("text({n})"),
                    Kind::ReadOnly => "read-only".into(),
                    Kind::Command => "command".into(),
                };
                println!("{sel:<28} {:<22} {:?}  {range}", p.key.to_string(), p.def.layer);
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
                    ("unit.sw_version", Some(Value::Int(i))) => format!("{}.{}.{}", (i >> 16) & 255, (i >> 8) & 255, i & 255),
                    ("unit.user", Some(Value::Int(i))) => dspctl_client::proto::key::user::name(*i as u32).to_string(),
                    ("unit.status" | "unit.access", Some(Value::Int(i))) => format!("0x{i:08x}"),
                    ("unit.ip" | "unit.subnet", Some(Value::Int(i))) => std::net::Ipv4Addr::from(*i as u32).to_string(),
                    _ => show(&p, v),
                };
                println!("{:<12} {text}", p.def.id.trim_start_matches("unit.").trim_start_matches("preset."));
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
                        map.insert(format!("preset.{}.name", k.channel), serde_json::to_value(v)?);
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
            let values = doc.get("values_raw").and_then(|v| v.as_object()).ok_or_else(|| anyhow!("not a dspctl dump"))?;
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
                .find(|(_, label)| label.to_ascii_lowercase() == n || label.to_ascii_lowercase().starts_with(&n))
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
            println!("user level: {}", dspctl_client::proto::key::user::name(u as u32));
            h.close().await;
        }
        Cmd::Meters { seconds } => {
            let h = connect(&cli).await?;
            h.want_meters(true);
            let mut rx = h.subscribe();
            let end = (*seconds > 0.0).then(|| tokio::time::Instant::now() + Duration::from_secs_f64(*seconds));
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
                        let f = |v: &[i8]| v.iter().map(|x| format!("{x:>5}")).collect::<Vec<_>>().join("");
                        print!(
                            "\rin {} | out {} | gr in {} | gr out {} | {}°C   ",
                            f(&m.vu_in),
                            f(&m.vu_out),
                            f(&m.gr_in),
                            f(&m.gr_out),
                            m.temperature.map(|t| t.to_string()).unwrap_or("-".into())
                        );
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
        Cmd::Watch => {
            let h = connect(&cli).await?;
            let mut rx = h.subscribe();
            let model = h.model();
            loop {
                match rx.recv().await {
                    Ok(Event::Value(k, v)) => {
                        let text = model.param(&k).map(|p| show(&p, Some(&v))).unwrap_or_else(|| v.to_string());
                        println!("{k} = {text}");
                    }
                    Ok(Event::Connection(s)) => println!("connection: {s:?}"),
                    Ok(Event::WriteMismatch { key, sent, echoed }) => println!("{key}: sent {sent}, unit has {echoed}"),
                    Ok(Event::WriteFailed(k)) => println!("{k}: write failed"),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_client::proto::model::SBD44_D4;

    #[test]
    fn selectors_are_unique() {
        let mut all: Vec<String> = SBD44_D4.global_params().iter().map(|p| selector_of(p, true)).collect();
        for ch in SBD44_D4.channels() {
            all.extend(SBD44_D4.channel_params(ch).iter().map(|p| selector_of(p, false)));
        }
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n);
        assert!(all.contains(&"out1.peq.freq.10".to_string()));
        assert!(all.contains(&"in1.peq.freq.15".to_string()));
        assert!(all.contains(&"out2.mixer.4".to_string()));
        assert!(all.contains(&"in3.blc.threshold.4".to_string()));
    }

    #[test]
    fn value_parsing() {
        let p = SBD44_D4.channel_params(0).into_iter().find(|p| p.def.id == "gain").unwrap();
        assert_eq!(parse_value(&p, "-6.5").unwrap(), Value::Int(-650));
        assert_eq!(parse_value(&p, "-6.5dB").unwrap(), Value::Int(-650));
        assert_eq!(parse_value(&p, "99").unwrap(), Value::Int(1200)); // clamped
        let t = SBD44_D4.channel_params(0).into_iter().find(|p| p.def.id == "peq.type").unwrap();
        assert_eq!(parse_value(&t, "low shelf").unwrap(), Value::Int(131));
    }
}

//! `rutis.json`: what a host runs.
//!
//! ```json
//! {
//!   "format": 1,
//!   "id": "main",
//!   "runtimes": {
//!     "node": { "project": "." },
//!     "py": { "project": ".", "python": ".venv/bin/python", "restart": "on-failure" },
//!     "go": { "dir": "plugins/go", "start": "on-demand", "idle": 60 },
//!     "swift": { "dir": "plugins/swift", "restart": "on-failure" }
//!   },
//!   "listen": [{ "name": "public", "address": "0.0.0.0:7443", "cert": "server.pem", "key": "server.key" }],
//!   "rows": [
//!     { "id": "weather", "name": "weather-plugin", "config": { "city": "Oslo" } },
//!     { "id": "office", "name": "rutis-host/dial", "config": { "address": "wss://office.example.com/rutis" } },
//!     { "id": "scanner", "name": "office:scanner", "config": { "dpi": 300 } }
//!   ]
//! }
//! ```
//!
//! Paths are relative to the file. Rows are rutis-loader rows; every service
//! name crosses between languages and nodes by name. A field the host does
//! not know is an error; in a row, a warning (the row runs without it), so
//! a misspelt one is not dropped without a word.
//!
//! `format` is the file's format, 1 when absent (no file before 0.10 has
//! one). A file of a newer format than this host reads is refused before
//! anything else in it is read, saying what to upgrade: its other fields
//! may mean what this host does not know.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use rutis::events::Mode;
use rutis::host::{EventModeCatalog, EventModePolicy};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::installer::Installed;
use crate::languages::LANGUAGES;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// The file's format (1 when absent); at most [`FORMAT`].
    #[serde(default = "default_format", deserialize_with = "format")]
    pub format: u64,
    /// This node's endpoint id, which the far ends of its sessions see.
    #[serde(default = "default_id")]
    pub id: String,
    #[serde(default)]
    pub runtimes: Runtimes,
    /// WebSocket listeners `rutis-host/listen` rows take connections on
    /// (`"listener": "<name>"`).
    #[serde(default)]
    pub listen: Vec<Listener>,
    /// The plugins `rutis-host add` installed, by row name (`@ana/wordcount`,
    /// `py:llm`): where each came from. Rows resolve as they always do.
    #[serde(default)]
    pub installed: std::collections::BTreeMap<String, Installed>,
    #[serde(default)]
    pub rows: Vec<Value>,
    /// Exact event names and the dispatch mode they expect
    /// ([`EventModeCatalog`]); unlisted events are unchecked.
    #[serde(default)]
    pub events: BTreeMap<String, Value>,
    /// What reading the file found wrong but went on without: the host
    /// shows these before it starts.
    #[serde(skip)]
    pub warnings: Vec<String>,
    /// The rows with a field the loader does not know, as (the row's id,
    /// else its place, and its line of [`HostConfig::warnings`]): `check
    /// --strict` fails on them (#935).
    #[serde(skip)]
    pub unknown_row_fields: Vec<(String, String)>,
}

/// One `events.<name>` entry in `rutis.json`.
#[derive(Debug, Clone, Copy)]
pub struct EventConfig {
    /// The dispatch mode this event expects.
    pub mode: Mode,
    /// What a mismatch does; `warn` when absent.
    pub on_mismatch: EventModePolicy,
}

const EVENT_MODES: &[&str] = &["emit", "parallel", "serial", "waterfall", "bail"];

impl EventConfig {
    /// Parse one `events.<name>` value, naming the entry in every error.
    fn parse(name: &str, value: &Value) -> Result<Self, String> {
        let Value::Object(fields) = value else {
            return Err(format!("events.{name}: expected an object"));
        };
        for key in fields.keys() {
            if key != "mode" && key != "on_mismatch" {
                return Err(format!(
                    "events.{name}: unknown field \"{key}\", expected \"mode\" or \"on_mismatch\""
                ));
            }
        }
        let mode = fields
            .get("mode")
            .ok_or_else(|| format!("events.{name}.mode: missing"))?;
        let mode = mode
            .as_str()
            .ok_or_else(|| format!("events.{name}.mode: expected a string"))?;
        let mode =
            parse_event_mode(mode).map_err(|error| format!("events.{name}.mode: {error}"))?;
        let on_mismatch = match fields.get("on_mismatch") {
            None => EventModePolicy::Warn,
            Some(value) => {
                let policy = value
                    .as_str()
                    .ok_or_else(|| format!("events.{name}.on_mismatch: expected a string"))?;
                parse_event_policy(policy)
                    .map_err(|error| format!("events.{name}.on_mismatch: {error}"))?
            }
        };
        Ok(Self { mode, on_mismatch })
    }
}

fn parse_event_mode(text: &str) -> Result<Mode, String> {
    match text {
        "emit" => Ok(Mode::Emit),
        "parallel" => Ok(Mode::Parallel),
        "serial" => Ok(Mode::Serial),
        "waterfall" => Ok(Mode::Waterfall),
        "bail" => Ok(Mode::Bail),
        other => {
            let known: Vec<String> = EVENT_MODES.iter().map(|mode| (*mode).to_owned()).collect();
            let hint = rutis::config::closest(other, &known)
                .map(|like| format!("; did you mean \"{like}\"?"))
                .unwrap_or_default();
            Err(format!(
                "unknown mode \"{other}\" (expected emit, parallel, serial, waterfall, or bail{hint})"
            ))
        }
    }
}

fn parse_event_policy(text: &str) -> Result<EventModePolicy, String> {
    match text {
        "warn" => Ok(EventModePolicy::Warn),
        "error" => Ok(EventModePolicy::Error),
        other => Err(format!(
            "unknown policy \"{other}\" (expected warn or error)"
        )),
    }
}

fn default_id() -> String {
    "host".into()
}

/// The newest `rutis.json` format this host reads. Formats start at 1.
pub const FORMAT: u64 = 1;

fn default_format() -> u64 {
    1
}

/// `format`, refused when it is not one this host reads.
fn format<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let format = u64::deserialize(deserializer)?;
    check_format(format).map_err(serde::de::Error::custom)?;
    Ok(format)
}

fn check_format(format: u64) -> Result<(), String> {
    match format {
        0 => Err(format!(
            "format 0 is not a rutis.json format: formats start at 1, and this rutis-host reads up to {FORMAT}"
        )),
        format if format > FORMAT => Err(format!(
            "this file is format {format}, this rutis-host reads up to {FORMAT}: upgrade rutis-host"
        )),
        _ => Ok(()),
    }
}

/// The file's `format`, checked before the rest of the file: a newer
/// format's other fields are unknown here, and the error to show is the
/// format's. Anything else wrong (not JSON, a `format` that is not a
/// whole number) is left to the full read, which says where.
fn check_newer_format(text: &str) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Format {
        format: Option<Value>,
    }
    match serde_json::from_str::<Format>(text) {
        Ok(Format {
            format: Some(Value::Number(format)),
        }) => format.as_u64().map_or(Ok(()), check_format),
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtimes {
    pub node: Option<NodeRuntime>,
    pub py: Option<PythonRuntime>,
    pub bun: Option<BunRuntime>,
    /// Go binaries, one runtime each, started when a row uses them.
    pub go: Option<GoRuntime>,
    /// Swift binaries (macOS), one runtime each, started when a row uses
    /// them: the same settings as Go's.
    pub swift: Option<SwiftRuntime>,
    /// The local runtimes (by key) that rows enabled with their defaults,
    /// the file not declaring them ([`HostConfig::enable_used_runtimes`]):
    /// one that cannot start is a warning, its rows fail, the host runs.
    #[serde(skip)]
    pub implicit: Vec<String>,
    /// `rutis-host dev --debug`: each local runtime starts under its
    /// debugger ([`crate::languages::Language::debugging`]). Not in the
    /// file.
    #[serde(skip)]
    pub debug: bool,
    /// Each line a plugin writes starts with the name of the row that
    /// wrote it (`[weather] `), or of its runtime when that cannot be told
    /// (`--prefix-output`; on in `dev`, off in `run`). Not in the file.
    #[serde(skip)]
    pub prefix_output: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRuntime {
    /// The Node project plugins are installed in (its package.json).
    #[serde(default = "here")]
    pub project: PathBuf,
    /// The `@arcships/rutis-runtime` package; by default the project's.
    #[serde(default)]
    pub runtime: Option<PathBuf>,
    /// What the host does when the runtime's process ends on its own
    /// (`no`, the default; `on-failure`; `exit`).
    #[serde(default)]
    pub restart: Restart,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BunRuntime {
    /// The project plugins are installed in (its package.json and
    /// node_modules); rows `bun:<module>` resolve from here.
    #[serde(default = "here")]
    pub project: PathBuf,
    /// The `@arcships/rutis-bun` package; by default the project's.
    #[serde(default)]
    pub runtime: Option<PathBuf>,
    /// The Bun executable; by default `bun` on `PATH`.
    #[serde(default)]
    pub program: Option<PathBuf>,
    /// What the host does when the runtime's process ends on its own
    /// (`no`, the default; `on-failure`; `exit`).
    #[serde(default)]
    pub restart: Restart,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PythonRuntime {
    /// Where plugin modules that are not installed are found.
    #[serde(default = "here")]
    pub project: PathBuf,
    /// The interpreter; by default `$VIRTUAL_ENV/bin/python`, then the
    /// project's `.venv/bin/python`, then `python3` (on Windows,
    /// `Scripts\python.exe` in those environments, then `python`).
    #[serde(default)]
    pub python: Option<PathBuf>,
    /// What the host does when the runtime's process ends on its own
    /// (`no`, the default; `on-failure`; `exit`).
    #[serde(default)]
    pub restart: Restart,
}

/// `runtimes.go` and `runtimes.swift`: the binaries of a compiled language,
/// one runtime each.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinaryRuntime {
    /// Every binary of the language in this directory (trusted as a whole:
    /// its files that contain the SDK's marker are run to read their
    /// manifests).
    #[serde(default)]
    pub dir: Option<PathBuf>,
    /// Binaries, each a runtime named after its file (`go-<name>`,
    /// `swift-<name>`).
    #[serde(default)]
    pub binaries: Vec<PathBuf>,
    /// `on-demand` (the default): a runtime starts when a row uses it;
    /// `eager`: every one starts with the host and keeps running.
    #[serde(default)]
    pub start: BinaryStart,
    /// Seconds an on-demand runtime stays idle before it stops (60).
    #[serde(default)]
    pub idle: Option<u64>,
    /// The directory the runtimes run in.
    #[serde(default = "here")]
    pub project: PathBuf,
    /// What the host does when a runtime's process ends on its own (`no`,
    /// the default; `on-failure`; `exit`), each runtime on its own.
    #[serde(default)]
    pub restart: Restart,
    /// A development build and its runtime's name (`rutis-host dev`).
    #[serde(skip)]
    pub dev: Option<(PathBuf, String)>,
}

/// `runtimes.go`: Go binaries.
pub type GoRuntime = BinaryRuntime;

/// `runtimes.swift`: Swift binaries.
pub type SwiftRuntime = BinaryRuntime;

/// What the host does when a local runtime's process ends on its own
/// (`runtimes.<node|py|bun|go|swift>.restart`; `docs/guide/rutis-host.md`, "When
/// a runtime ends").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Restart {
    /// Nothing: its rows wait, the host runs on.
    #[default]
    No,
    /// Start it again after a backoff, up to a limit
    /// ([`crate::restart::Backoff`]).
    OnFailure,
    /// Stop the host, which exits 3, for its process manager to restart.
    Exit,
}

impl Restart {
    /// As `rutis.json` writes it.
    pub fn name(self) -> &'static str {
        match self {
            Restart::No => "no",
            Restart::OnFailure => "on-failure",
            Restart::Exit => "exit",
        }
    }
}

/// When a compiled language's runtimes start (`runtimes.<go|swift>.start`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BinaryStart {
    #[default]
    OnDemand,
    Eager,
}

/// `runtimes.go.start`.
pub type GoStart = BinaryStart;

impl BinaryRuntime {
    /// Refuse settings that cannot work together, as `runtimes.<key>`.
    pub fn validate(&self, key: &str) -> Result<(), String> {
        if self.dir.is_none() && self.binaries.is_empty() && self.dev.is_none() {
            return Err(format!("runtimes.{key} needs a dir or binaries"));
        }
        if self.start == BinaryStart::Eager && self.idle.is_some() {
            return Err(format!(
                "runtimes.{key}: eager runtimes keep running, so idle does not apply to them"
            ));
        }
        Ok(())
    }
}

/// The interpreter of the virtual environment `venv`.
pub fn venv_python(venv: &Path) -> PathBuf {
    match cfg!(windows) {
        true => venv.join("Scripts").join("python.exe"),
        false => venv.join("bin").join("python"),
    }
}

/// The interpreter used when no environment names one.
pub const DEFAULT_PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// `path` as a `file:` URL (percent-encoded, with a drive letter on
/// Windows); a relative path, which has none, as `file://<path>`.
pub fn file_url(path: &Path) -> String {
    match url::Url::from_file_path(path) {
        Ok(url) => url.into(),
        Err(()) => format!("file://{}", path.display()),
    }
}

fn here() -> PathBuf {
    PathBuf::from(".")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    pub name: String,
    pub address: SocketAddr,
    /// TLS certificate and key (PEM); `RUTIS_CERT` / `RUTIS_KEY` otherwise.
    #[serde(default)]
    pub cert: Option<PathBuf>,
    #[serde(default)]
    pub key: Option<PathBuf>,
}

impl HostConfig {
    /// Read `path`; relative paths in it become relative to its directory.
    pub fn read(path: &Path) -> Result<Self, String> {
        Self::parse(&read_text(path)?, path)
    }

    /// The configuration `text`, read from `path` ([`HostConfig::read`]).
    pub fn parse(text: &str, path: &Path) -> Result<Self, String> {
        Self::parse_beside(text, path, &Runtimes::default())
    }

    /// [`HostConfig::read`] of a file whose rows also run in the runtimes
    /// `provided`, which something else configures: `rutis.dev.json` beside
    /// the plugin project's own runtime, which `rutis-host dev` sets up. A
    /// runtime `provided` has is not one the file leaves undeclared.
    pub fn read_beside(path: &Path, provided: &Runtimes) -> Result<Self, String> {
        Self::parse_beside(&read_text(path)?, path, provided)
    }

    /// The `events` entries, parsed and named, in name order.
    pub fn events(&self) -> Result<BTreeMap<String, EventConfig>, String> {
        self.events
            .iter()
            .map(|(name, value)| Ok((name.clone(), EventConfig::parse(name, value)?)))
            .collect()
    }

    /// The event mode catalog this configuration declares, validated;
    /// empty when it declares none.
    pub fn event_catalog(&self) -> Result<EventModeCatalog, String> {
        let mut catalog = EventModeCatalog::new();
        for (name, entry) in self.events()? {
            catalog = catalog.expect_with(name, entry.mode, entry.on_mismatch);
        }
        catalog.validate().map_err(|error| match &*error {
            rutis::host::ErrorKind::Validation { issues } => issues.join("; "),
            other => other.to_string(),
        })?;
        Ok(catalog)
    }

    /// [`HostConfig::parse`], beside the runtimes `provided`
    /// ([`HostConfig::read_beside`]).
    pub fn parse_beside(text: &str, path: &Path, provided: &Runtimes) -> Result<Self, String> {
        check_newer_format(text).map_err(|error| format!("{}: {error}", path.display()))?;
        let mut config: Self =
            serde_json::from_str(text).map_err(|error| format!("{}: {error}", path.display()))?;
        config
            .name_installed()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        config
            .event_catalog()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let mut unknown = Vec::new();
        check_rows(&config.rows, "rows", &mut unknown)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let in_file = |warning: &str| format!("{}: {warning}", path.display());
        config.unknown_row_fields = unknown
            .iter()
            .map(|(row, warning)| (row.clone(), in_file(warning)))
            .collect();
        config.warnings = unknown
            .iter()
            .map(|(_, warning)| warning.clone())
            .chain(config.enable_used_runtimes_beside(provided))
            .map(|warning| in_file(&warning))
            .collect();
        let base = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        config.rebase(base);
        // A language whose runtime this machine cannot run is refused now,
        // not once its binary starts: Swift's binaries run on macOS only.
        for language in LANGUAGES {
            if language.configured(&config.runtimes) {
                language
                    .available()
                    .map_err(|error| format!("{}: {error}", path.display()))?;
            }
        }
        Ok(config)
    }

    /// Name each record of `installed` by its key, refusing a key that is
    /// not a row name `add` writes.
    fn name_installed(&mut self) -> Result<(), String> {
        for (row, record) in self.installed.iter_mut() {
            *record = Installed::of_row(row, record.from.clone()).ok_or_else(|| {
                format!(
                    "installed.{row}: name it by its row: a Node package, or bun:, py:, go: or swift: and the plugin"
                )
            })?;
        }
        Ok(())
    }

    /// Enable, with its defaults, each local runtime that enabled rows use
    /// but `runtimes` does not declare (a `py:` row without `runtimes.py`),
    /// as if it declared `"py": {}` (#666); one line each, saying so.
    /// Before [`HostConfig::rebase`]: the defaults are relative to the file.
    pub fn enable_used_runtimes(&mut self) -> Vec<String> {
        self.enable_used_runtimes_beside(&Runtimes::default())
    }

    /// [`HostConfig::enable_used_runtimes`], but for the runtimes
    /// `provided` (configured elsewhere, [`HostConfig::read_beside`]),
    /// which are neither enabled here nor said to be undeclared.
    pub fn enable_used_runtimes_beside(&mut self, provided: &Runtimes) -> Vec<String> {
        let mut names = Vec::new();
        rows_named(&self.rows, &mut names);
        let mut said = Vec::new();
        for language in LANGUAGES {
            let key = language.key();
            // A connection row of that name takes its rows (`gpu:embedder`).
            let connection = self.rows.iter().any(|row| {
                row["id"] == key
                    && (row["name"] == crate::connect::DIAL
                        || row["name"] == crate::connect::LISTEN)
            });
            if language.configured(&self.runtimes) || language.configured(provided) || connection {
                continue;
            }
            let rows: Vec<&str> = names
                .iter()
                .filter(|name| language.runs_by_default(name))
                .map(String::as_str)
                .collect();
            if let Some(first) = rows.first() {
                language.enable_default(&mut self.runtimes);
                self.runtimes.implicit.push(key.to_owned());
                said.push(format!(
                    "rows use the {key} runtime ({first}{}), which runtimes does not declare: \
                     it runs with its defaults; declare \"runtimes\": {{ \"{key}\": {{}} }} to say so",
                    match rows.len() {
                        1 => String::new(),
                        n => format!(" and {} more", n - 1),
                    }
                ));
            }
        }
        said
    }

    /// Make the relative paths in this configuration relative to `base`.
    /// `base` is made absolute first, so a plugin file's row is a `file:` URL
    /// even when `base` was relative to the working directory (`rutis-host
    /// run rutis.json`, the usual way): `file://./plugin.mjs` names no file.
    pub fn rebase(&mut self, base: &Path) {
        // `Path::parent` of a bare file name is empty: the working directory.
        let base = match base.as_os_str().is_empty() {
            true => Path::new("."),
            false => base,
        };
        let base = &std::path::absolute(base).unwrap_or_else(|_| base.to_owned());
        let at = |path: &mut PathBuf| {
            if path.is_relative() {
                // Without the `.` components (`<base>/.` for the default
                // project), which errors would show.
                *path = base.join(&*path).components().collect();
            }
        };
        for language in LANGUAGES {
            language.rebase(&mut self.runtimes, &at);
        }
        for listener in &mut self.listen {
            for path in [&mut listener.cert, &mut listener.key]
                .into_iter()
                .flatten()
            {
                at(path);
            }
        }
        // A plugin file named relative to the configuration. `Url` percent-
        // encodes spaces and the like, which a bare `display()` would not.
        for row in &mut self.rows {
            if let Some(name) = row["name"].as_str() {
                let relative = ["./", "../"]
                    .iter()
                    .chain(if cfg!(windows) {
                        &[".\\", "..\\"][..]
                    } else {
                        &[]
                    })
                    .any(|prefix| name.starts_with(prefix));
                if relative {
                    row["name"] = json!(file_url(&base.join(name)));
                }
            }
        }
    }

    /// Add `other`'s runtimes (where this has none), listeners and rows.
    pub fn merge(&mut self, mut other: HostConfig) {
        for language in LANGUAGES {
            let taken = !language.configured(&self.runtimes);
            language.merge(&mut self.runtimes, &mut other.runtimes);
            // Taken as rows of the other enabled it: still implicit.
            let key = language.key();
            if taken
                && other
                    .runtimes
                    .implicit
                    .iter()
                    .any(|implicit| implicit == key)
            {
                self.runtimes.implicit.push(key.to_owned());
            }
        }
        self.listen.extend(other.listen);
        self.rows.extend(other.rows);
        self.warnings.extend(other.warnings);
        self.unknown_row_fields.extend(other.unknown_row_fields);
    }

    /// No two `rutis-host/listen` rows on one listener accept the same
    /// token (#702): a connection presenting it could not be told apart. A
    /// disabled row counts: enabling it would clash. The tokens are read
    /// from the environment.
    pub fn check_listener_tokens(&self) -> Result<(), String> {
        shared_tokens(&self.accepting(), &|name| std::env::var(name).ok())
    }

    /// What accepts connections with the host's tokens: every
    /// `rutis-host/listen` row, its own token `RUTIS_TOKEN_<row id>` on its
    /// listener (disabled ones too, named so).
    pub fn accepting(&self) -> Vec<Accepting> {
        let mut entries = Vec::new();
        for row in &self.rows {
            let (Some(id), Some(listener)) =
                (row["id"].as_str(), row["config"]["listener"].as_str())
            else {
                continue;
            };
            if row["name"] != crate::connect::LISTEN {
                continue;
            }
            let disabled = match row["disabled"] == true {
                true => " (disabled)",
                false => "",
            };
            entries.push(Accepting {
                listener: listener.to_owned(),
                entry: format!("row {id}{disabled}"),
                name: id.to_owned(),
            });
        }
        entries
    }

    /// The rows as the loader takes them.
    pub fn rows(&self) -> Vec<Value> {
        self.rows.clone()
    }
}

/// The text of the configuration file `path`.
pub fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!(
            "{}: {error}: name the configuration, as `rutis-host run path/to/rutis.json`",
            path.display()
        ),
        _ => format!("{}: {error}", path.display()),
    })
}

/// The fields of a row (rutis-loader's; `config` holds a group's rows).
const ROW_FIELDS: &[&str] = &[
    "id",
    "name",
    "config",
    "inject",
    "isolate",
    "disabled",
    "group",
    "instanced",
];

/// Each row field the loader does not know, in `rows` and in groups, as
/// the row (its id, else its place) and a warning, in `ignored` (the
/// loader ignores it), with the field meant when it is close to one; a
/// row that is not an object is an error.
fn check_rows(rows: &[Value], at: &str, ignored: &mut Vec<(String, String)>) -> Result<(), String> {
    let known: Vec<String> = ROW_FIELDS.iter().map(|field| field.to_string()).collect();
    for (index, row) in rows.iter().enumerate() {
        let Some(fields) = row.as_object() else {
            return Err(format!("{at}[{index}]: a row is an object"));
        };
        let place = match row["id"].as_str() {
            Some(id) => format!("{at}[{index}] (id {id:?})"),
            None => format!("{at}[{index}]"),
        };
        let key = match row["id"].as_str() {
            Some(id) => id.to_owned(),
            None => format!("{at}[{index}]"),
        };
        for unknown in fields
            .keys()
            .filter(|key| !ROW_FIELDS.contains(&key.as_str()))
        {
            let like = rutis::config::closest(unknown, &known)
                .map(|like| format!(" (did you mean `{like}`?)"))
                .unwrap_or_default();
            ignored.push((
                key.clone(),
                format!(
                    "{place}: unknown field `{unknown}` is ignored{like}; a row has {}",
                    ROW_FIELDS
                        .iter()
                        .map(|field| format!("`{field}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        if let Some(error) = row["name"].as_str().and_then(binary_qualified) {
            return Err(format!("{place}: {error}"));
        }
        let group = !matches!(
            fields.get("group"),
            None | Some(Value::Null | Value::Bool(false))
        );
        if let (true, Some(children)) = (group, row["config"].as_array()) {
            check_rows(children, &format!("{place}.config"), ignored)?;
        }
    }
    Ok(())
}

/// A row name that picks a Go or Swift binary (`go-<binary>:<plugin>`),
/// which 0.19 removed: what to write instead.
fn binary_qualified(name: &str) -> Option<String> {
    let (runtime, plugin) = name.split_once(':')?;
    let (key, title) = [("go", "Go"), ("swift", "Swift")]
        .into_iter()
        .find(|(key, _)| {
            runtime
                .strip_prefix(key)
                .is_some_and(|rest| rest.len() > 1 && rest.starts_with('-'))
        })?;
    Some(format!(
        "the row name {name} names a {title} binary, which rutis 0.19 removed: \
         write {key}:{plugin}; a plugin name is in one binary only \
         (https://github.com/arcships/rutis/blob/main/docs/migration-0.19.md)"
    ))
}

/// The names of the rows in `rows` and the groups in it that are not
/// disabled (`"disabled": true`), in order.
fn rows_named(rows: &[Value], names: &mut Vec<String>) {
    for row in rows {
        if row["disabled"] == true {
            continue;
        }
        if let Some(name) = row["name"].as_str() {
            names.push(name.to_owned());
        }
        let group = !matches!(
            row.get("group"),
            None | Some(Value::Null | Value::Bool(false))
        );
        if let (true, Some(children)) = (group, row["config"].as_array()) {
            rows_named(children, names);
        }
    }
}

/// The token of the connection row `row` (presented when it dials,
/// accepted when it listens): `RUTIS_TOKEN_<ROW>` (upper case, `-` as `_`).
pub fn token(row: &str) -> Option<String> {
    token_in(row, &|name| std::env::var(name).ok()).map(|(_, token)| token)
}

/// `RUTIS_TOKEN_<NAME>` for `name`: upper case, `-` as `_`.
fn token_variable(name: &str) -> String {
    format!("RUTIS_TOKEN_{}", name.to_uppercase().replace('-', "_"))
}

/// [`token`] with the variables `env` gives: the variable it came from,
/// and the token.
fn token_in(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<(String, String)> {
    let variable = token_variable(name);
    env(&variable).map(|token| (variable, token))
}

/// An entry that accepts connections on a listener, with the token of
/// `name` ([`token`]).
#[derive(Debug, Clone)]
pub struct Accepting {
    /// The listener's name (of `listen`).
    pub listener: String,
    /// How an error names it: `row phone`.
    pub entry: String,
    /// The name its token is for: `RUTIS_TOKEN_<NAME>`.
    pub name: String,
}

/// An error for the first two `entries` on one listener that accept the
/// same token (the variables `env` gives), naming both and the variable to
/// set. Entries without a token are not compared, nor two with one name
/// (row ids are unique).
/// No token is ever printed (#702).
pub fn shared_tokens(
    entries: &[Accepting],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(), String> {
    for (index, first) in entries.iter().enumerate() {
        for second in &entries[index + 1..] {
            if first.name == second.name || first.listener != second.listener {
                continue;
            }
            let (Some((first_variable, first_token)), Some((second_variable, second_token))) =
                (token_in(&first.name, env), token_in(&second.name, env))
            else {
                continue;
            };
            if first_token != second_token {
                continue;
            }
            let accept = match first_variable == second_variable {
                true => format!(
                    "{} and {} both accept {first_variable}",
                    first.entry, second.entry
                ),
                false => format!(
                    "{} accepts {first_variable} and {} accepts {second_variable}, the same token",
                    first.entry, second.entry
                ),
            };
            return Err(format!(
                "listener {}: {accept}, so a connection presenting it cannot be told \
                 apart: give {first_variable} or {second_variable} another value",
                first.listener
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn accepting(listener: &str, entry: &str, name: &str) -> Accepting {
        Accepting {
            listener: listener.to_owned(),
            entry: entry.to_owned(),
            name: name.to_owned(),
        }
    }

    /// The variables `set` names, as the environment would give them.
    fn variables(set: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let set: Vec<(String, String)> = set
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        move |name| {
            set.iter()
                .find(|(variable, _)| variable == name)
                .map(|(_, value)| value.clone())
        }
    }

    /// guarantee: host/credentials-from-env
    /// Two entries on one listener accepting one token: an error naming
    /// both and the variables to change; never the token itself (#702).
    #[test]
    fn entries_accepting_one_token_on_a_listener_are_refused() {
        let entries = [
            accepting("public", "row main", "main"),
            accepting("public", "row phone", "phone"),
        ];
        let refused = shared_tokens(
            &entries,
            &variables(&[
                ("RUTIS_TOKEN_MAIN", "secret"),
                ("RUTIS_TOKEN_PHONE", "secret"),
            ]),
        )
        .unwrap_err();
        assert_eq!(
            refused,
            "listener public: row main accepts RUTIS_TOKEN_MAIN and row phone \
             accepts RUTIS_TOKEN_PHONE, the same token, so a connection presenting it \
             cannot be told apart: give RUTIS_TOKEN_MAIN or RUTIS_TOKEN_PHONE another value"
        );
        assert!(!refused.contains("secret"));
    }

    /// The host side reads only `RUTIS_TOKEN_<NAME>`: a bare `RUTIS_TOKEN`
    /// is no entry's token, so it is never compared (#695).
    #[test]
    fn a_bare_rutis_token_is_no_entrys_token() {
        let set = variables(&[("RUTIS_TOKEN", "secret")]);
        assert_eq!(token_in("main", &set), None);
        let entries = [
            accepting("public", "row main", "main"),
            accepting("public", "row phone", "phone"),
        ];
        assert!(shared_tokens(&entries, &set).is_ok());
    }

    proptest! {
        /// guarantee: host/credentials-from-env
        ///
        /// For any row name and any values: its token is the one in
        /// `RUTIS_TOKEN_<NAME>` (upper case, `-` as `_`), and a bare
        /// `RUTIS_TOKEN` is never a row's, whatever else the environment
        /// holds — the row's own variable wins over every other one.
        #[test]
        fn only_the_rows_own_variable_is_read(
            name in "[a-z][a-z0-9-]{0,12}",
            own in ".{0,32}",
            shared in ".{0,32}",
            other in ".{0,32}",
        ) {
            let variable = token_variable(&name);
            prop_assert_eq!(
                variable.clone(),
                format!("RUTIS_TOKEN_{}", name.to_uppercase().replace('-', "_"))
            );
            let expected_variable = variable.clone();
            let environment = |asked: &str| match asked {
                asked if asked == expected_variable.as_str() => Some(own.clone()),
                "RUTIS_TOKEN" => Some(shared.clone()),
                "RUTIS_TOKEN_OTHER" => Some(other.clone()),
                _ => None,
            };
            prop_assert_eq!(
                token_in(&name, &environment),
                Some((variable, own.clone()))
            );
            // The shared token alone is no row's; nor is a neighbour's.
            let bare = |asked: &str| (asked == "RUTIS_TOKEN").then(|| shared.clone());
            prop_assert_eq!(token_in(&name, &bare), None);
            let neighbour =
                |asked: &str| (asked == "RUTIS_TOKEN_OTHER").then(|| other.clone());
            prop_assert_eq!(token_in(&name, &neighbour), None);
        }
    }

    /// guarantee: host/connection-plugins
    /// Two `rutis-host/listen` rows on one listener with one token cannot
    /// be told apart (#702); on two listeners they can.
    #[test]
    fn listen_rows_on_one_listener_need_their_own_tokens() {
        let config: HostConfig = serde_json::from_value(json!({
            "listen": [
                { "name": "public", "address": "127.0.0.1:0" },
                { "name": "private", "address": "127.0.0.1:0" }
            ],
            "rows": [
                { "id": "phone", "name": "rutis-host/listen", "config": { "listener": "public" } },
                { "id": "watch", "name": "rutis-host/listen", "config": { "listener": "public" }, "disabled": true },
                { "id": "tablet", "name": "rutis-host/listen", "config": { "listener": "private" } }
            ]
        }))
        .unwrap();
        let entries = config.accepting();
        let same = variables(&[
            ("RUTIS_TOKEN_PHONE", "secret"),
            ("RUTIS_TOKEN_WATCH", "secret"),
        ]);
        assert_eq!(
            shared_tokens(&entries, &same).unwrap_err(),
            "listener public: row phone accepts RUTIS_TOKEN_PHONE and row watch (disabled) \
             accepts RUTIS_TOKEN_WATCH, the same token, so a connection presenting it cannot \
             be told apart: give RUTIS_TOKEN_PHONE or RUTIS_TOKEN_WATCH another value"
        );
        let apart = variables(&[
            ("RUTIS_TOKEN_PHONE", "secret"),
            ("RUTIS_TOKEN_TABLET", "secret"),
        ]);
        assert!(shared_tokens(&entries, &apart).is_ok());
    }

    /// Tokens of their own, other listeners, an entry without a token, or
    /// one name twice (refused elsewhere): no error.
    #[test]
    fn entries_with_tokens_of_their_own_pass() {
        let one = [
            accepting("public", "row main", "main"),
            accepting("public", "row phone", "phone"),
        ];
        let passes = |entries: &[Accepting], set: &[(&str, &str)]| {
            shared_tokens(entries, &variables(set)).is_ok()
        };
        assert!(passes(
            &one,
            &[("RUTIS_TOKEN_MAIN", "a"), ("RUTIS_TOKEN_PHONE", "b")]
        ));
        assert!(passes(&one, &[("RUTIS_TOKEN_PHONE", "b")]));
        assert!(passes(&one, &[]));
        let apart = [
            accepting("public", "row main", "main"),
            accepting("private", "row phone", "phone"),
        ];
        assert!(passes(
            &apart,
            &[("RUTIS_TOKEN_MAIN", "a"), ("RUTIS_TOKEN_PHONE", "a")]
        ));
        let named_twice = [
            accepting("public", "row phone", "phone"),
            accepting("public", "row phone", "phone"),
        ];
        assert!(passes(&named_twice, &[("RUTIS_TOKEN_PHONE", "a")]));
    }

    /// guarantee: host/config-paths-and-defaults
    #[test]
    #[cfg(unix)]
    fn paths_are_relative_to_the_file() {
        let mut config: HostConfig = serde_json::from_value(json!({
            "runtimes": { "node": {}, "py": { "python": ".venv/bin/python" } }
        }))
        .unwrap();
        config.rows = vec![
            json!({ "id": "llm", "name": "./dev/fake.ts" }),
            json!({ "id": "w", "name": "weather" }),
        ];
        config.rebase(Path::new("/srv/app"));
        assert_eq!(config.rows[0]["name"], "file:///srv/app/dev/fake.ts");
        assert_eq!(config.rows[1]["name"], "weather");
        assert_eq!(
            config.runtimes.node.unwrap().project,
            Path::new("/srv/app/.")
        );
        assert_eq!(
            config.runtimes.py.unwrap().python.unwrap(),
            Path::new("/srv/app/.venv/bin/python")
        );
        assert!(serde_json::from_value::<HostConfig>(json!({ "unknown": 1 })).is_err());
    }

    /// Rows of a language whose runtime `runtimes` does not declare enable
    /// it with its defaults, saying so once (#666); a declared runtime, a
    /// connection row of that name, a disabled row or an npm name do not.
    /// guarantee: host/config-paths-and-defaults
    #[test]
    #[cfg(unix)]
    fn rows_enable_the_runtime_they_use() {
        let text = json!({
            "rows": [
                { "id": "llm", "name": "py:llmbox" },
                { "id": "g", "group": true, "config": [
                    { "id": "tool", "name": "py:tool" },
                    { "id": "ts", "name": "./plugins/fake.ts" },
                ] },
                { "id": "off", "name": "bun:off", "disabled": true },
                { "id": "w", "name": "weather" },
            ]
        })
        .to_string();
        let config = HostConfig::parse(&text, Path::new("/srv/app/rutis.json")).unwrap();
        assert_eq!(
            config.runtimes.py.as_ref().unwrap().project,
            Path::new("/srv/app/.")
        );
        assert!(config.runtimes.node.is_some());
        assert!(config.runtimes.bun.is_none());
        assert_eq!(
            config.warnings,
            [
                "/srv/app/rutis.json: rows use the node runtime (./plugins/fake.ts), which runtimes does not declare: it runs with its defaults; declare \"runtimes\": { \"node\": {} } to say so",
                "/srv/app/rutis.json: rows use the py runtime (py:llmbox and 1 more), which runtimes does not declare: it runs with its defaults; declare \"runtimes\": { \"py\": {} } to say so",
            ]
        );
        // Declared, or a connection row's: nothing added, nothing said.
        let declared = json!({
            "runtimes": { "py": { "python": "/usr/bin/python3" } },
            "rows": [
                { "id": "a", "name": "py:a" },
                { "id": "bun", "name": "rutis-host/dial", "config": { "address": "wss://edge/rutis" } },
                { "id": "b", "name": "bun:b" }
            ],
        })
        .to_string();
        let config = HostConfig::parse(&declared, Path::new("/srv/app/rutis.json")).unwrap();
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert!(config.runtimes.bun.is_none());
        assert!(config.runtimes.implicit.is_empty());
        assert_eq!(
            config.runtimes.py.unwrap().python.unwrap(),
            Path::new("/usr/bin/python3")
        );
        // A `bun:` row enables Bun; what rows enable is recorded as such.
        let bun = json!({ "rows": [{ "id": "b", "name": "bun:b" }] }).to_string();
        let config = HostConfig::parse(&bun, Path::new("/srv/app/rutis.json")).unwrap();
        assert_eq!(
            config.runtimes.bun.as_ref().unwrap().project,
            Path::new("/srv/app/.")
        );
        assert_eq!(config.runtimes.implicit, ["bun"]);
    }

    #[test]
    fn go_runtimes_are_checked() {
        let parse =
            |value: serde_json::Value| -> GoRuntime { serde_json::from_value(value).unwrap() };
        assert!(parse(json!({ "dir": "plugins/go" })).validate("go").is_ok());
        assert!(
            parse(json!({ "binaries": ["bin/netkit"], "start": "eager" }))
                .validate("go")
                .is_ok()
        );
        let none = parse(json!({})).validate("swift").unwrap_err();
        assert!(
            none.contains("runtimes.swift needs a dir or binaries"),
            "{none}"
        );
        let both = parse(json!({ "dir": "d", "start": "eager", "idle": 30 }))
            .validate("go")
            .unwrap_err();
        assert!(both.contains("idle does not apply"), "{both}");
        let mut config: HostConfig = serde_json::from_value(json!({
            "runtimes": { "go": { "dir": "plugins/go", "binaries": ["bin/netkit"] } }
        }))
        .unwrap();
        // Absolute on every platform: on Windows, `/srv/host` gets a drive.
        let base = std::path::absolute("/srv/host").unwrap();
        config.rebase(&base);
        let go = config.runtimes.go.unwrap();
        assert_eq!(go.dir.unwrap(), base.join("plugins/go"));
        assert_eq!(go.binaries[0], base.join("bin/netkit"));
        assert_eq!(go.project, base.join("."));
    }

    /// guarantee: events/mode-catalog
    #[test]
    fn an_events_catalog_is_read_and_validated() {
        let config = HostConfig::parse(
            r#"{"format":1,"events":{"message":{"mode":"bail"},"http/request":{"mode":"waterfall","on_mismatch":"error"}}}"#,
            Path::new("rutis.json"),
        )
        .unwrap();
        let catalog = config.event_catalog().unwrap();
        assert_eq!(
            catalog.get("message"),
            Some((Mode::Bail, EventModePolicy::Warn))
        );
        assert_eq!(
            catalog.get("http/request"),
            Some((Mode::Waterfall, EventModePolicy::Error))
        );
    }

    /// guarantee: events/mode-catalog
    #[test]
    fn a_misspelt_event_mode_names_the_spelling() {
        let error = HostConfig::parse(
            r#"{"format":1,"events":{"message":{"mode":"baill"}}}"#,
            Path::new("rutis.json"),
        )
        .unwrap_err();
        assert!(
            error.contains(
                "rutis.json: events.message.mode: unknown mode \"baill\" (expected emit, parallel, serial, waterfall, or bail; did you mean \"bail\"?)"
            ),
            "{error}"
        );
    }

    /// guarantee: events/mode-catalog
    #[test]
    fn a_bad_policy_and_reserved_event_are_refused() {
        let policy = HostConfig::parse(
            r#"{"format":1,"events":{"message":{"mode":"bail","on_mismatch":"ignore"}}}"#,
            Path::new("rutis.json"),
        )
        .unwrap_err();
        assert!(
            policy.contains(
                "rutis.json: events.message.on_mismatch: unknown policy \"ignore\" (expected warn or error)"
            ),
            "{policy}"
        );
        let reserved = HostConfig::parse(
            r#"{"format":1,"events":{"rutis/row":{"mode":"emit"}}}"#,
            Path::new("rutis.json"),
        )
        .unwrap_err();
        assert!(
            reserved.contains(
                "rutis.json: events.rutis/row: rutis/* events are owned by the host and cannot be configured here"
            ),
            "{reserved}"
        );
    }
}

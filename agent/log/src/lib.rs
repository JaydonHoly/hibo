//! 诊断日志：控制台可读，文件 JSON，按天轮转。
//!
//! 日志不是状态。它不参与恢复，也不进入 turns 事件流。
//! 级别由 `HIBO_LOG` 决定，默认 `info`。日志路径固定为 `<home>/logs`，
//! 不读 config.toml，配置损坏时仍可记录。

use chrono::{DateTime, Days, Local, NaiveDate};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

const LOG_DIR: &str = "logs";
const LOG_NAME: &str = "agent.log";
const KEEP_DAYS: u64 = 7;

pub struct Logging {
    pub file: Option<PathBuf>,
    pub warnings: Vec<String>,
}

/// 初始化全局日志。文件不可写时降级为仅控制台，不中断启动。
pub fn init(home: &Path) -> Logging {
    let mut warnings = Vec::new();
    let (filter, filter_warning) = env_filter(std::env::var("HIBO_LOG").ok().as_deref());
    if let Some(warning) = filter_warning {
        warnings.push(warning);
    }
    let console = fmt::layer()
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal());

    let writer = match open(home) {
        Ok(writer) => Some(writer),
        Err(error) => {
            warnings.push(format!("cannot open log file: {error}"));
            None
        }
    };

    let file = writer.as_ref().map(DailyFile::path);
    let registry = tracing_subscriber::registry().with(filter).with(console);
    let result = match writer {
        Some(writer) => registry
            .with(fmt::layer().json().with_ansi(false).with_writer(writer))
            .try_init(),
        None => registry.try_init(),
    };
    if let Err(error) = result {
        warnings.push(format!("logging already initialised: {error}"));
    }
    Logging { file, warnings }
}

/// 解析 `HIBO_LOG`。非法表达式回退到 `info`，并返回一条警告。
fn env_filter(value: Option<&str>) -> (EnvFilter, Option<String>) {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => match EnvFilter::try_new(value) {
            Ok(filter) => (filter, None),
            Err(error) => (
                EnvFilter::new("info"),
                Some(format!(
                    "HIBO_LOG {value:?} is not a valid filter ({error}); using info"
                )),
            ),
        },
        None => (EnvFilter::new("info"), None),
    }
}

fn open(home: &Path) -> io::Result<DailyFile> {
    let dir = home.join(LOG_DIR);
    create_dir(&dir)?;
    DailyFile::open(&dir)
}

fn create_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[derive(Clone)]
struct DailyFile {
    dir: PathBuf,
    state: Arc<Mutex<State>>,
}

struct State {
    date: NaiveDate,
    file: File,
}

impl DailyFile {
    fn open(dir: &Path) -> io::Result<Self> {
        let today = Local::now().date_naive();
        rotate_stale(dir, today)?;
        prune(dir, today)?;
        let file = open_append(&dir.join(LOG_NAME))?;
        Ok(Self {
            dir: dir.to_owned(),
            state: Arc::new(Mutex::new(State { date: today, file })),
        })
    }

    fn path(&self) -> PathBuf {
        self.dir.join(LOG_NAME)
    }

    fn write_line(&self, buf: &[u8]) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let today = Local::now().date_naive();
        if today != state.date {
            self.rotate(&mut state, today)?;
        }
        state.file.write_all(buf)
    }

    fn rotate(&self, state: &mut State, today: NaiveDate) -> io::Result<()> {
        let _ = state.file.flush();
        let current = self.dir.join(LOG_NAME);
        let dated = self
            .dir
            .join(format!("{LOG_NAME}.{}", state.date.format("%Y-%m-%d")));
        if current.exists() {
            let _ = fs::rename(&current, &dated);
        }
        state.file = open_append(&current)?;
        state.date = today;
        let _ = prune(&self.dir, today);
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn rotate_stale(dir: &Path, today: NaiveDate) -> io::Result<()> {
    let current = dir.join(LOG_NAME);
    let Ok(metadata) = fs::metadata(&current) else {
        return Ok(());
    };
    let Ok(modified) = metadata.modified() else {
        return Ok(());
    };
    let file_date = DateTime::<Local>::from(modified).date_naive();
    if file_date != today {
        let dated = dir.join(format!("{LOG_NAME}.{}", file_date.format("%Y-%m-%d")));
        let _ = fs::rename(&current, dated);
    }
    Ok(())
}

fn prune(dir: &Path, today: NaiveDate) -> io::Result<()> {
    let Some(cutoff) = today.checked_sub_days(Days::new(KEEP_DAYS - 1)) else {
        return Ok(());
    };
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(suffix) = name.strip_prefix("agent.log.") else {
            continue;
        };
        let Ok(date) = NaiveDate::parse_from_str(suffix, "%Y-%m-%d") else {
            continue;
        };
        if date < cutoff {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

impl<'a> fmt::MakeWriter<'a> for DailyFile {
    type Writer = Writer<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        Writer(self)
    }
}

struct Writer<'a>(&'a DailyFile);

impl Write for Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_line(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("agent-log-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn date(value: &str) -> NaiveDate {
        NaiveDate::parse_from_str(value, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn writes_to_current_file() {
        let root = dir("write");
        let file = DailyFile::open(&root).unwrap();
        file.write_line(b"{\"event\":\"test\"}\n").unwrap();
        let text = fs::read_to_string(root.join(LOG_NAME)).unwrap();
        assert_eq!(text, "{\"event\":\"test\"}\n");
    }

    #[test]
    fn rotates_to_dated_file() {
        let root = dir("rotate");
        let file = DailyFile::open(&root).unwrap();
        file.write_line(b"first\n").unwrap();

        file.state.lock().unwrap().date = date("2026-01-01");
        let mut state = file.state.lock().unwrap();
        file.rotate(&mut state, date("2026-01-02")).unwrap();
        drop(state);

        assert_eq!(
            fs::read_to_string(root.join("agent.log.2026-01-01")).unwrap(),
            "first\n"
        );
        assert!(fs::read_to_string(root.join(LOG_NAME)).unwrap().is_empty());
    }

    #[test]
    fn prune_keeps_seven_days() {
        let root = dir("prune");
        let today = date("2026-12-12");
        for offset in 0..10 {
            let day = today - Days::new(offset);
            fs::write(root.join(format!("agent.log.{day}")), b"x").unwrap();
        }
        prune(&root, today).unwrap();

        assert!(root.join("agent.log.2026-12-12").exists());
        assert!(root.join("agent.log.2026-12-06").exists());
        assert!(!root.join("agent.log.2026-12-05").exists());
        assert!(!root.join("agent.log.2026-12-03").exists());
    }

    #[cfg(unix)]
    #[test]
    fn directory_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let home = dir("home");
        let logging = init(&home);
        assert!(logging.warnings.is_empty());
        let mode = fs::metadata(home.join(LOG_DIR))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn invalid_filter_falls_back_with_warning() {
        let (_, warning) = env_filter(Some("notalevel=weird"));
        assert!(warning.is_some(), "invalid filter must warn");

        let (_, warning) = env_filter(Some("debug"));
        assert!(warning.is_none(), "valid filter must not warn");

        let (_, warning) = env_filter(None);
        assert!(warning.is_none(), "missing filter must not warn");
    }
}

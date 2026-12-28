use super::{NEW_COPY, ORIGINAL, OTHER, SOURCE, TRANSLATED};
use log::{Level, Log, Metadata, Record};
use std::sync::Mutex;

struct Delivery {
    pending: String,
    completed: String,
}

pub(super) struct TestLog(Mutex<Delivery>);

pub(super) static TEST_LOG: TestLog = TestLog::new();

impl TestLog {
    const fn new() -> Self {
        Self(Mutex::new(Delivery {
            pending: String::new(),
            completed: String::new(),
        }))
    }

    // Publish even a silent job before waking the fixture's completion receiver.
    pub(super) fn complete(&self) {
        let mut delivery = self.0.lock().unwrap();
        delivery.completed = std::mem::take(&mut delivery.pending);
    }

    pub(super) fn last_delivery(&self) -> String {
        self.0.lock().unwrap().completed.clone()
    }
}

fn assert_private(message: &str) {
    for private in [SOURCE, TRANSLATED, ORIGINAL, OTHER, NEW_COPY] {
        assert!(!message.contains(private), "桌面日志泄漏输入内容");
    }
}

impl Log for TestLog {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        let message = record.args().to_string();
        assert_private(&message);
        let target = record.target();
        let level = record.level();
        if target.ends_with("::desktop::undo") && level <= Level::Warn {
            eprintln!("{message}");
        }
        if (target.ends_with("::desktop::job") && level <= Level::Info)
            || (target.ends_with("::desktop::worker") && level <= Level::Warn)
        {
            self.0.lock().unwrap().pending = message;
        }
    }

    fn flush(&self) {}
}

pub(super) fn assert_reason(reason: &str) {
    let delivery = TEST_LOG.0.lock().unwrap();
    let line = &delivery.completed;
    assert_private(line);
    assert!(line.contains(reason), "期待原因 {reason}，实际日志 {line}");
}

fn emit(logger: &TestLog, target: &str, level: Level, message: &str) {
    logger.log(
        &Record::builder()
            .target(target)
            .level(level)
            .args(format_args!("{message}"))
            .build(),
    );
}

#[test]
fn delivery_follows_completion_not_unrelated_logs() {
    let logger = TestLog::new();
    let job = "space_translate::desktop::job";
    let worker = "space_translate::desktop::worker";
    emit(&logger, job, Level::Info, "已在原选区填入译文，保留前后文字。");
    emit(&logger, job, Level::Debug, "剪贴板提交与回填 12 μs");
    emit(&logger, worker, Level::Info, "工作线程就绪");
    emit(&logger, "space_translate::desktop", Level::Info, "已启动");
    logger.complete();
    emit(&logger, worker, Level::Warn, "翻译请求线程已退出");
    assert!(logger.last_delivery().contains("已在原选区填入译文"));
    logger.complete();
    assert_eq!(logger.last_delivery(), "翻译请求线程已退出");
    logger.complete();
    assert!(logger.last_delivery().is_empty());
}

#[test]
#[should_panic(expected = "桌面日志泄漏输入内容")]
fn unrelated_trace_records_are_still_checked_for_leaks() {
    emit(
        &TestLog::new(),
        "space_translate::desktop::clipboard",
        Level::Trace,
        NEW_COPY,
    );
}

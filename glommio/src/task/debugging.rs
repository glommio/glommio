//! A task debugger that captures the state of in-flight tasks and allows
//! third-party code to introspect into the state of the scheduler.
//! Use the `debugging` feature flag to enable.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread::ThreadId,
    time::{Duration, Instant},
};

use glommio_core::__private::task::{task_meta_ptr, CompactHeader};

/// Per-task debugger metadata stored inline in each Glommio task allocation.
pub(crate) struct DebugTaskMeta {
    pub(crate) owner_thread: ThreadId,
    debugger_count: Arc<AtomicUsize>,
}

impl Drop for DebugTaskMeta {
    fn drop(&mut self) {
        self.debugger_count.fetch_sub(1, Ordering::Relaxed);
    }
}

thread_local! {
    static DEBUGGER: RefCell<Option<TaskDebugger>> = const { RefCell::new(None) };
}

/// Provide facilities to inspect the lifecycle of glommio tasks
#[derive(Debug)]
pub struct TaskDebugger {
    label: Option<&'static str>,
    registry: HashMap<*const (), TaskInfo>,
    filter: fn(Option<&'static str>) -> bool,
    task_count: Arc<AtomicUsize>,
    context: Vec<&'static str>,
}

impl TaskDebugger {
    /// Set label for the next glommio task to be spawned. Labels are
    /// used for filtering tasks to inspect.
    pub fn set_label(label: &'static str) {
        Self::with(|dbg| {
            dbg.label = Some(label);
        });
    }

    /// Set the filter function
    pub fn set_filter(filter: fn(Option<&str>) -> bool) {
        Self::with(|dbg| {
            dbg.filter = filter;
        });
    }

    /// Print the list of tasks which are older than the specified duration.
    pub fn debug_aged_tasks(older_than: Duration) {
        Self::with(|dbg| {
            let mut count = 0;
            for v in dbg.registry.values() {
                let age = v.ts.elapsed();
                if age > older_than {
                    count += 1;
                    dbg.debug_task_info(v, format!("age: {age:?}").as_str());
                }
            }
            if count > 0 {
                log::debug!("found {count} tasks older than {older_than:?}");
            }
        })
    }

    /// Returns a count of tasks which are not destroyed yet.
    pub fn task_count() -> usize {
        Self::with(|dbg| dbg.task_count.load(Ordering::Relaxed))
    }
}

impl TaskDebugger {
    fn with<F, R>(f: F) -> R
    where
        F: FnOnce(&mut TaskDebugger) -> R,
    {
        Self::try_with(f).expect("task debugger is unavailable during thread teardown")
    }

    /// Executors may destroy tasks after this thread-local debugger is gone.
    fn try_with<F, R>(f: F) -> Option<R>
    where
        F: FnOnce(&mut TaskDebugger) -> R,
    {
        DEBUGGER
            .try_with(|dbg| {
                let mut dbg = dbg.borrow_mut();
                if dbg.is_none() {
                    *dbg = Some(TaskDebugger {
                        label: None,
                        registry: HashMap::new(),
                        filter: has_label,
                        task_count: Arc::new(AtomicUsize::new(0)),
                        context: Vec::new(),
                    });
                }
                f(dbg.as_mut().unwrap())
            })
            .ok()
    }

    pub(crate) fn create_meta() -> DebugTaskMeta {
        DebugTaskMeta {
            owner_thread: std::thread::current().id(),
            debugger_count: Self::counter(),
        }
    }

    pub(crate) fn counter() -> Arc<AtomicUsize> {
        let counter = Self::try_with(|dbg| Arc::clone(&dbg.task_count))
            .unwrap_or_else(|| Arc::new(AtomicUsize::new(0)));
        counter.fetch_add(1, Ordering::Relaxed);
        counter
    }

    pub(crate) fn register(ptr: *const ()) {
        Self::try_with(|dbg| {
            let label = dbg.label.take();
            if (dbg.filter)(label) {
                dbg.registry.insert(ptr, TaskInfo::new(ptr, label));
            }
        });
    }

    pub(crate) fn detach(ptr: *const ()) {
        Self::try_with(|dbg| {
            dbg.registry.remove(&ptr);
        });
    }

    /// # Safety
    /// `ptr` must point to a live task allocated by `glommio` with
    /// `LinuxTaskHooks` (`Meta = DebugTaskMeta`).
    pub(crate) fn enter(ptr: *const (), ctx: &'static str) -> bool {
        let owner_thread = unsafe { (*(task_meta_ptr(ptr) as *const DebugTaskMeta)).owner_thread };
        if owner_thread != std::thread::current().id() {
            return false;
        }

        Self::try_with(|dbg| {
            if let Some(info) = dbg.registry.get(&ptr) {
                dbg.context.push(ctx);
                dbg.debug_task_info(info, "");
                return true;
            }
            false
        })
        .unwrap_or(false)
    }

    pub(crate) fn leave() {
        Self::try_with(|dbg| {
            dbg.context.pop();
        });
    }

    /// Enters a task debugger scope and returns a guard that leaves it on drop.
    pub(crate) fn enter_guard(ptr: *const (), ctx: &'static str) -> DebugScopeGuard {
        DebugScopeGuard {
            entered: Self::enter(ptr, ctx),
        }
    }

    /// # Safety
    /// `info.ptr` stays registered only while the task header is live on this
    /// owner thread.
    fn debug_task_info(&self, info: &TaskInfo, msg: &str) {
        let header = unsafe { CompactHeader::from_raw(info.ptr) };
        log::debug!(
            "[{:?}] [{}] [label:{}] [{}] {}",
            info.ptr,
            header,
            info.label.unwrap_or(""),
            self.context.join("|"),
            msg,
        )
    }
}

#[derive(Debug)]
struct TaskInfo {
    ptr: *const (),
    label: Option<&'static str>,
    ts: Instant,
}

impl TaskInfo {
    fn new(ptr: *const (), label: Option<&'static str>) -> Self {
        Self {
            ptr,
            label,
            ts: Instant::now(),
        }
    }
}

/// Scope guard returned by [`TaskDebugger::enter_guard`].
pub(crate) struct DebugScopeGuard {
    entered: bool,
}

impl Drop for DebugScopeGuard {
    fn drop(&mut self) {
        if self.entered {
            TaskDebugger::leave();
        }
    }
}

fn has_label(label: Option<&'static str>) -> bool {
    label.is_some()
}

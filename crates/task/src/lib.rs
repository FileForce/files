use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

pub type TaskFuture<O> = Pin<Box<dyn Future<Output = O> + Send + 'static>>;

/// A typed unit of work. The input owns everything the future needs; the
/// output is returned through [`TaskHandle`].
pub struct Task<I, O> {
    pub input: I,
    pub output: Option<O>,
    pub task: fn(I) -> TaskFuture<O>,
    pub background: bool,
}

impl<I, O> Task<I, O> {
    pub fn new(input: I, task: fn(I) -> TaskFuture<O>) -> Self {
        Self {
            input,
            output: None,
            task,
            background: true,
        }
    }

    pub fn background(mut self, background: bool) -> Self {
        self.background = background;
        self
    }
}

pub struct BulkTask<I, O> {
    pub input: Vec<I>,
    pub output: Option<Vec<O>>,
    pub task: fn(I) -> TaskFuture<O>,
    pub background: bool,
}

impl<I, O> BulkTask<I, O> {
    pub fn new(input: Vec<I>, task: fn(I) -> TaskFuture<O>) -> Self {
        Self {
            input,
            output: None,
            task,
            background: true,
        }
    }

    pub fn background(mut self, background: bool) -> Self {
        self.background = background;
        self
    }
}

fn sync_future<I, O, E>(input: (I, fn(I) -> Result<O, E>)) -> TaskFuture<Result<O, E>>
where
    I: Send + 'static,
    O: Send + 'static,
    E: Send + 'static,
{
    let (input, work) = input;
    Box::pin(async move { work(input) })
}

pub fn synchronous<I, O, E>(
    input: I,
    work: fn(I) -> Result<O, E>,
) -> Task<(I, fn(I) -> Result<O, E>), Result<O, E>>
where
    I: Send + 'static,
    O: Send + 'static,
    E: Send + 'static,
{
    Task::new((input, work), sync_future)
}

pub struct TaskHandle<O> {
    id: u64,
    output: mpsc::Receiver<O>,
}

impl<O> TaskHandle<O> {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn wait(self) -> O {
        self.output.recv().expect("task ended without an output")
    }

    pub fn wait_optional(self) -> Option<O> {
        self.output.recv().ok()
    }
}

pub fn spawn<I, O>(task: Task<I, O>) -> TaskHandle<O>
where
    I: Send + 'static,
    O: Send + 'static,
{
    spawn_named("future", std::any::type_name::<I>(), task)
}

pub struct PreparedTask<I, O> {
    id: u64,
    kind: &'static str,
    task: Task<I, O>,
    completed: fn(&O) -> Result<(), String>,
}

impl<I, O> PreparedTask<I, O>
where
    I: Send + 'static,
    O: Send + 'static,
{
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn input(&self) -> &I {
        &self.task.input
    }

    pub fn run(self) -> TaskHandle<O> {
        let (sender, output) = mpsc::channel();
        let id = self.id;
        let kind = self.kind;
        let background = self.task.background;
        let completed = self.completed;
        let execute = move || {
            if !start(id) {
                return;
            }
            let result = futures_executor::block_on((self.task.task)(self.task.input));
            finish(id, completed(&result));
            let _ = sender.send(result);
        };
        let worker = std::thread::Builder::new()
            .name(kind.into())
            .spawn(execute)
            .expect("failed to spawn task");
        if !background && let Err(payload) = worker.join() {
            std::panic::resume_unwind(payload);
        }
        TaskHandle { id, output }
    }
}

pub fn prepare_named<I, O>(
    kind: &'static str,
    label: impl Into<String>,
    task: Task<I, O>,
) -> PreparedTask<I, O> {
    PreparedTask {
        id: queue(kind, label),
        kind,
        task,
        completed: |_| Ok(()),
    }
}

pub fn prepare_result_named<I, O, E>(
    kind: &'static str,
    label: impl Into<String>,
    task: Task<I, Result<O, E>>,
) -> PreparedTask<I, Result<O, E>>
where
    E: std::fmt::Display,
{
    fn completed<O, E: std::fmt::Display>(result: &Result<O, E>) -> Result<(), String> {
        result.as_ref().map(|_| ()).map_err(ToString::to_string)
    }
    PreparedTask {
        id: queue(kind, label),
        kind,
        task,
        completed: completed::<O, E>,
    }
}

pub fn spawn_named<I, O>(
    kind: &'static str,
    label: impl Into<String>,
    task: Task<I, O>,
) -> TaskHandle<O>
where
    I: Send + 'static,
    O: Send + 'static,
{
    prepare_named(kind, label, task).run()
}

pub fn spawn_result_named<I, O, E>(
    kind: &'static str,
    label: impl Into<String>,
    task: Task<I, Result<O, E>>,
) -> TaskHandle<Result<O, E>>
where
    I: Send + 'static,
    O: Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    prepare_result_named(kind, label, task).run()
}

pub fn spawn_bulk_named<I, O>(
    kind: &'static str,
    label: impl Into<String>,
    task: BulkTask<I, O>,
) -> TaskHandle<Vec<O>>
where
    I: Send + 'static,
    O: Send + 'static,
{
    spawn_bulk(kind, label, task, |_| false)
}

pub fn spawn_bulk_result_named<I, O, E>(
    kind: &'static str,
    label: impl Into<String>,
    task: BulkTask<I, Result<O, E>>,
) -> TaskHandle<Vec<Result<O, E>>>
where
    I: Send + 'static,
    O: Send + 'static,
    E: Send + 'static,
{
    spawn_bulk(kind, label, task, Result::is_err)
}

fn spawn_bulk<I, O>(
    kind: &'static str,
    label: impl Into<String>,
    task: BulkTask<I, O>,
    failed: fn(&O) -> bool,
) -> TaskHandle<Vec<O>>
where
    I: Send + 'static,
    O: Send + 'static,
{
    let (sender, output) = mpsc::channel();
    let id = queue(kind, label);
    let background = task.background;
    let execute = move || {
        if !start(id) {
            return;
        }
        let total = task.input.len();
        set_progress(id, 0, total, 0);
        let results = futures_executor::block_on(async move {
            let mut results = Vec::with_capacity(total);
            let mut failures = 0;
            for input in task.input {
                let result = (task.task)(input).await;
                if failed(&result) {
                    failures += 1;
                }
                results.push(result);
                set_progress(id, results.len(), total, failures);
            }
            results
        });
        finish(id, Ok(()));
        let _ = sender.send(results);
    };
    let worker = std::thread::Builder::new()
        .name(kind.into())
        .spawn(execute)
        .expect("failed to spawn bulk task");
    if !background && let Err(payload) = worker.join() {
        std::panic::resume_unwind(payload);
    }
    TaskHandle { id, output }
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Queued,
    Running,
    Done,
    Failed(String),
    Cancelled,
}

impl State {
    pub fn label(&self) -> &'static str {
        match self {
            State::Queued => "Queued",
            State::Running => "Running",
            State::Done => "Done",
            State::Failed(_) => "Failed",
            State::Cancelled => "Cancelled",
        }
    }

    pub fn finished(&self) -> bool {
        matches!(self, State::Done | State::Failed(_) | State::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Progress {
    pub completed: usize,
    pub total: usize,
    pub failed: usize,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub kind: &'static str,
    pub label: String,
    pub state: State,
    pub progress: Option<Progress>,
    pub queued: Instant,
    pub started: Option<Instant>,
    pub finished: Option<Instant>,
}

impl Job {
    pub fn duration(&self) -> Option<Duration> {
        let started = self.started?;
        Some(
            self.finished
                .unwrap_or_else(Instant::now)
                .duration_since(started),
        )
    }

    pub fn wait(&self) -> Duration {
        self.started
            .unwrap_or_else(Instant::now)
            .duration_since(self.queued)
    }
}

const KEEP_FINISHED: usize = 400;

#[derive(Default)]
struct Registry {
    next: u64,
    jobs: VecDeque<Job>,
    retry: Vec<(&'static str, fn(&str))>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

fn with<T>(change: impl FnOnce(&mut Registry) -> T) -> T {
    let mut guard = REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    change(guard.get_or_insert_with(Default::default))
}

pub fn queue(kind: &'static str, label: impl Into<String>) -> u64 {
    with(|registry| {
        registry.next += 1;
        let id = registry.next;
        registry.jobs.push_back(Job {
            id,
            kind,
            label: label.into(),
            state: State::Queued,
            progress: None,
            queued: Instant::now(),
            started: None,
            finished: None,
        });
        trim(registry);
        id
    })
}

pub fn start(id: u64) -> bool {
    with(
        |registry| match registry.jobs.iter_mut().find(|job| job.id == id) {
            Some(job) if job.state == State::Cancelled => false,
            Some(job) => {
                job.state = State::Running;
                job.started = Some(Instant::now());
                true
            }
            None => true,
        },
    )
}

fn set_progress(id: u64, completed: usize, total: usize, failed: usize) {
    with(|registry| {
        if let Some(job) = registry.jobs.iter_mut().find(|job| job.id == id) {
            job.progress = Some(Progress {
                completed,
                total,
                failed,
            });
        }
    });
}

pub fn finish(id: u64, result: Result<(), String>) {
    with(|registry| {
        if let Some(job) = registry.jobs.iter_mut().find(|job| job.id == id) {
            job.state = match result {
                Ok(()) => State::Done,
                Err(error) => State::Failed(error),
            };
            job.finished = Some(Instant::now());
        }
        trim(registry);
    });
}

pub fn run<T, E: std::fmt::Display>(
    kind: &'static str,
    label: impl Into<String>,
    work: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let id = queue(kind, label);
    start(id);
    let result = work();
    finish(id, result.as_ref().map(|_| ()).map_err(ToString::to_string));
    result
}

pub fn cancel(id: u64) {
    with(|registry| {
        if let Some(job) = registry
            .jobs
            .iter_mut()
            .find(|job| job.id == id && job.state == State::Queued)
        {
            job.state = State::Cancelled;
            job.finished = Some(Instant::now());
        }
    });
}

pub fn on_retry(kind: &'static str, retry: fn(&str)) {
    with(|registry| {
        if !registry.retry.iter().any(|(known, _)| *known == kind) {
            registry.retry.push((kind, retry));
        }
    });
}

pub fn can_retry(kind: &str) -> bool {
    with(|registry| registry.retry.iter().any(|(known, _)| *known == kind))
}

pub fn retry(id: u64) {
    let found = with(|registry| {
        let job = registry.jobs.iter().find(|job| job.id == id)?.clone();
        let retry = registry.retry.iter().find(|(kind, _)| *kind == job.kind)?.1;
        Some((retry, job.label))
    });
    if let Some((retry, label)) = found {
        retry(&label);
    }
}

pub fn clear_finished() {
    with(|registry| registry.jobs.retain(|job| !job.state.finished()));
}

pub fn jobs() -> Vec<Job> {
    with(|registry| registry.jobs.iter().cloned().collect())
}

fn trim(registry: &mut Registry) {
    let finished = registry
        .jobs
        .iter()
        .filter(|job| job.state.finished())
        .count();
    let mut extra = finished.saturating_sub(KEEP_FINISHED);
    registry.jobs.retain(|job| {
        if extra > 0 && job.state.finished() {
            extra -= 1;
            false
        } else {
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_futures_return_output_and_appear_in_devtools() {
        fn double(input: u64) -> TaskFuture<u64> {
            Box::pin(async move { input * 2 })
        }
        let foreground = spawn_named(
            "test future",
            "foreground",
            Task::new(21, double).background(false),
        );
        assert_eq!(foreground.wait(), 42);
        assert!(jobs().iter().any(|job| {
            job.kind == "test future" && job.label == "foreground" && job.state == State::Done
        }));
        let background = spawn(Task::new(5, double));
        let id = background.id();
        assert_eq!(background.wait(), 10);
        assert!(
            jobs()
                .iter()
                .any(|job| job.id == id && job.state == State::Done)
        );

        fn fail(_: ()) -> TaskFuture<Result<(), String>> {
            Box::pin(async { Err("expected".into()) })
        }
        let failed = spawn_result_named(
            "test result",
            "failure",
            Task::new((), fail).background(false),
        );
        assert!(failed.wait().is_err());
        assert!(jobs().iter().any(|job| {
            job.kind == "test result"
                && matches!(&job.state, State::Failed(error) if error == "expected")
        }));
    }

    #[test]
    fn bulk_tasks_share_one_job_and_report_progress() {
        fn convert(input: u64) -> TaskFuture<Result<u64, String>> {
            Box::pin(async move {
                if input == 2 {
                    Err("expected".into())
                } else {
                    Ok(input * 2)
                }
            })
        }
        let handle = spawn_bulk_result_named(
            "bulk test",
            "three items",
            BulkTask::new(vec![1, 2, 3], convert).background(false),
        );
        assert_eq!(
            handle
                .wait()
                .into_iter()
                .filter_map(Result::ok)
                .collect::<Vec<_>>(),
            vec![2, 6]
        );
        let job = jobs()
            .into_iter()
            .find(|job| job.kind == "bulk test")
            .unwrap();
        assert_eq!(job.state, State::Done);
        assert_eq!(
            job.progress,
            Some(Progress {
                completed: 3,
                total: 3,
                failed: 1
            })
        );
    }

    #[test]
    fn synchronous_tasks_can_run_inside_an_executor() {
        fn double(input: u64) -> Result<u64, String> {
            Ok(input * 2)
        }
        let output = futures_executor::block_on(async {
            spawn_result_named(
                "nested synchronous test",
                "nested",
                synchronous(21, double).background(false),
            )
            .wait()
        });
        assert_eq!(output, Ok(42));
    }

    #[test]
    fn prepared_tasks_are_visible_and_cancellable_before_a_worker_runs_them() {
        fn ready(_: ()) -> TaskFuture<()> {
            Box::pin(async {})
        }
        let task = prepare_named(
            "prepared test",
            "waiting",
            Task::new((), ready).background(false),
        );
        let id = task.id();
        assert!(
            jobs()
                .iter()
                .any(|job| job.id == id && job.state == State::Queued)
        );
        cancel(id);
        assert!(task.run().wait_optional().is_none());
        assert!(
            jobs()
                .iter()
                .any(|job| job.id == id && job.state == State::Cancelled)
        );
    }

    #[test]
    fn jobs_move_through_their_states_and_can_be_cancelled_or_retried() {
        let done = queue("test-kind", "a");
        assert!(start(done));
        finish(done, Ok(()));
        let failed = run("test-kind", "b", || Err::<(), _>("broken"));
        assert!(failed.is_err());
        let skipped = queue("test-kind", "c");
        cancel(skipped);
        assert!(!start(skipped), "a cancelled job is skipped by its worker");
        let state = |id: u64| {
            jobs()
                .into_iter()
                .find(|job| job.id == id)
                .map(|job| job.state)
        };
        assert_eq!(state(done), Some(State::Done));
        assert_eq!(state(skipped), Some(State::Cancelled));
        assert!(matches!(state(done + 1), Some(State::Failed(error)) if error == "broken"));
        static RETRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        on_retry("test-kind", |label| {
            RETRIED.store(label == "b", std::sync::atomic::Ordering::Relaxed)
        });
        retry(done + 1);
        assert!(RETRIED.load(std::sync::atomic::Ordering::Relaxed));
    }
}

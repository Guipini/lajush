//! Integration tests for starting the shell's tasks through a host's `TaskSpawner`.

#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicI64, AtomicUsize, Ordering},
};

use anyhow::Result;
use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::{
    ErrorKind,
    extensions::{
        DefaultErrorFormatter, DefaultProcessLauncher, DefaultTaskSpawner, ShellExtensions,
        ShellExtensionsImpl, TaskSpawner,
    },
    signals::Signals,
    tasks::{JobInfo, TaskHandle},
};

/// Counts the tasks it's asked to start, and starts them as the default
/// spawner does.
#[derive(Clone, Default)]
struct CountingSpawner {
    spawned: Arc<AtomicUsize>,
    spawned_blocking: Arc<AtomicUsize>,
}

impl TaskSpawner for CountingSpawner {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.spawned.fetch_add(1, Ordering::Relaxed);
        DefaultTaskSpawner.spawn(future)
    }

    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        self.spawned_blocking.fetch_add(1, Ordering::Relaxed);
        DefaultTaskSpawner.spawn_blocking(future)
    }
}

/// Starts tasks with [`tokio::task::spawn_local`], so they run on the
/// [`tokio::task::LocalSet`] the caller drives, as a host whose thread isn't
/// driven by tokio would start them.
#[derive(Clone, Default)]
struct LocalSpawner;

impl TaskSpawner for LocalSpawner {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let handle = tokio::task::spawn_local(future);
        TaskHandle::from_future(async move {
            handle
                .await
                .map_err(|err| ErrorKind::TaskError(Box::new(err)).into())
        })
    }

    #[allow(
        clippy::async_yields_async,
        reason = "the future yields the finished task's handle"
    )]
    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        // Only the caller's thread can run the task, so it can't help but hold
        // the caller up: hand back its handle once it has finished.
        let task = self.spawn(future);
        async move {
            let result = task.await;
            TaskHandle::from_future(std::future::ready(result))
        }
    }
}

/// Numbers the jobs it starts, from 1001 on.
#[derive(Clone, Default)]
struct NumberingSpawner {
    started: Arc<AtomicI64>,
}

/// A job's number.
struct Number(i64);

impl JobInfo for Number {
    fn process_id(&self) -> Pin<Box<dyn Future<Output = Option<i64>> + Send + '_>> {
        Box::pin(std::future::ready(Some(self.0)))
    }
}

impl TaskSpawner for NumberingSpawner {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        DefaultTaskSpawner.spawn(future)
    }

    fn spawn_job<F, SE>(
        &self,
        future: F,
        _shell: &brush_core::Shell<SE>,
        _command_line: &str,
        _signals: &Arc<Signals>,
    ) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
        SE: ShellExtensions,
    {
        let number = 1001 + self.started.fetch_add(1, Ordering::Relaxed);
        self.spawn(future).with_info(Arc::new(Number(number)))
    }

    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        DefaultTaskSpawner.spawn_blocking(future)
    }
}

type ShellWith<TS> =
    brush_core::Shell<ShellExtensionsImpl<DefaultErrorFormatter, DefaultProcessLauncher, TS>>;

/// Runs `script` in a shell that starts its tasks with `spawner`, returning the
/// shell.
async fn shell_after<TS: TaskSpawner>(spawner: TS, script: &str) -> Result<ShellWith<TS>> {
    let mut shell = brush_core::Shell::builder_with_extensions::<
        ShellExtensionsImpl<DefaultErrorFormatter, DefaultProcessLauncher, TS>,
    >()
    .default_builtins(BuiltinSet::BashMode)
    .task_spawner(spawner)
    .build()
    .await?;

    let params = shell.default_exec_params();
    let _ = shell
        .run_string(script, &brush_core::SourceInfo::default(), &params)
        .await?;

    Ok(shell)
}

/// Runs `script` in a shell that starts its tasks with `spawner`, returning the
/// script's exit status.
async fn run<TS: TaskSpawner>(spawner: TS, script: &str) -> Result<u8> {
    Ok(shell_after(spawner, script).await?.last_exit_status())
}

/// A script whose pipeline stages, asynchronous list, and command substitutions
/// all run as tasks, and which succeeds only if each of them produced its output.
const SCRIPT: &str = r#"
    piped=$(echo hi | { read -r line; echo "${line}!"; })
    background=$(echo bg & wait)
    [[ ${piped} == "hi!" && ${background} == "bg" ]]
"#;

#[tokio::test]
async fn the_shells_tasks_are_started_by_the_hosts_spawner() -> Result<()> {
    let spawner = CountingSpawner::default();

    assert_eq!(run(spawner.clone(), SCRIPT).await?, 0);

    assert!(spawner.spawned.load(Ordering::Relaxed) > 0);
    assert!(spawner.spawned_blocking.load(Ordering::Relaxed) > 0);

    Ok(())
}

#[tokio::test]
async fn the_shell_runs_with_tasks_on_a_local_set() -> Result<()> {
    let status = tokio::task::LocalSet::new()
        .run_until(run(LocalSpawner, SCRIPT))
        .await?;

    assert_eq!(status, 0);

    Ok(())
}

/// As in bash, `$!` is empty until there's a job, names the last job even once it has
/// ended, and is known in subshells.
#[tokio::test]
async fn the_last_job_has_the_id_its_spawner_gave_it() -> Result<()> {
    const JOBS: &str = r#"
        seen="[$!]"
        : &
        seen+="[$!]"
        wait
        seen+="[$!][$(echo "$!")]"
        : | : &
        coproc :
        seen+="[$!]$(: & echo "[$!]")[$!]"
        wait
        [[ ${seen} == "[][1001][1001][1001][1003][1004][1003]" ]]
    "#;

    assert_eq!(run(NumberingSpawner::default(), JOBS).await?, 0);

    // A spawner that says nothing of its jobs leaves `$!` empty.
    assert_eq!(run(CountingSpawner::default(), ": & [[ -z $! ]]").await?, 0);

    Ok(())
}

#[tokio::test]
async fn a_subshell_lists_the_jobs_of_its_parent() -> Result<()> {
    let shell = shell_after(NumberingSpawner::default(), ": first & : second &").await?;
    assert!(shell.jobs().inherited().is_empty());

    let subshell = shell.clone().clone();
    let mut listed = Vec::new();
    for job in subshell.jobs().inherited() {
        let id = job.info.process_id().await;
        listed.push((job.id, job.command_line.as_str(), job.is_current, id));
    }

    assert!(subshell.jobs().jobs.is_empty());
    assert_eq!(
        listed,
        [
            (1, ": first", false, Some(1001)),
            (2, ": second", true, Some(1002))
        ]
    );

    Ok(())
}

use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Duration;
use std::{fs::File, io::Write, path::Path};

use anyhow::Result;
use factorio_manager::error::FactorioError;
use factorio_manager::factorio_instance::{FactorioInstance, FactorioProcess};
use factorio_manager::save_file::SaveFile;
use factorio_manager::{
    expected_mods::{ExpectedMods, check_expected_mods},
    factorio_install_dir::FactorioInstallDir,
    save_file::WrittenSaveFile,
};
use futures::{AsyncBufReadExt, Stream, StreamExt};
use log::{debug, info};
use replay_script::{ExitSignal, MsgLevel, ReplayMsg};
use tokio::time::{Instant, sleep};

use crate::config::RunRules;

#[derive(Clone, Debug)]
pub struct ReplayReport {
    pub max_msg_level: MsgLevel,
    pub win_condition_not_completed: bool,
    pub messages: Vec<String>,
}

impl ReplayReport {
    pub fn to_exit_code(&self) -> i32 {
        match self.max_msg_level {
            MsgLevel::Info => 0,
            MsgLevel::Warn => 1,
            MsgLevel::Error => 2,
        }
    }
}

pub async fn run_replay(
    install_dir: &FactorioInstallDir,
    WrittenSaveFile(save_path, save_file): &mut WrittenSaveFile,
    rules: &RunRules,
    expected_mods: &ExpectedMods,
    log_path: &Path,
) -> Result<ReplayReport, FactorioError> {
    let version = save_file.get_factorio_version()?;
    info!(
        "=== Running replay ===\nSave file: {}\nSave version: {}",
        save_path.display(),
        version
    );

    let mut instance = get_instance(install_dir, save_file).await?;
    do_pre_run_checks(&mut instance, save_path, expected_mods).await?;
    let installed_save_path = install_replay_script(save_path, save_file, rules).await?;
    run_and_log_replay(&instance, &installed_save_path, log_path, rules).await
}

async fn get_instance(
    install_dir: &FactorioInstallDir,
    save_file: &mut SaveFile<File>,
) -> Result<FactorioInstance, FactorioError> {
    let version = save_file.get_factorio_version()?;
    install_dir.get_or_download_factorio(version).await
}

async fn do_pre_run_checks(
    instance: &mut FactorioInstance,
    save_path: &Path,
    expected_mods: &ExpectedMods,
) -> Result<(), FactorioError> {
    info!("Doing pre-run checks");
    let mod_versions = instance.get_mod_versions(save_path).await?;
    check_expected_mods(expected_mods, &mod_versions)?;
    debug!("Pre-run checks passed");
    Ok(())
}

async fn install_replay_script(
    save_path: &Path,
    save_file: &mut SaveFile<File>,
    rules: &RunRules,
) -> Result<PathBuf, FactorioError> {
    info!("Installing replay script");
    let replay_script = &rules.replay_scripts;
    debug!("Enabled checks: {:?}", replay_script);
    let installed_save_path = save_path.with_extension("installed.zip");
    save_file.install_replay_script_to(&mut File::create(&installed_save_path)?, replay_script)?;
    Ok(installed_save_path)
}

async fn run_and_log_replay(
    instance: &FactorioInstance,
    installed_save_path: &Path,
    log_path: &Path,
    rules: &RunRules,
) -> Result<ReplayReport, FactorioError> {
    let result = run_and_log_replay_inner(instance, installed_save_path, log_path, rules).await;
    copy_factorio_log(instance, log_path);
    result
}

async fn run_and_log_replay_inner(
    instance: &FactorioInstance,
    installed_save_path: &Path,
    log_path: &Path,
    rules: &RunRules,
) -> Result<ReplayReport, FactorioError> {
    info!("Starting replay. Log file at {}", log_path.display());
    let mut log_file = File::create(log_path)?;

    // Phase 1: replay
    let mut process = instance.spawn_replay(installed_save_path)?;
    let output = record_output(&mut process, &mut log_file).await?;

    process.terminate();
    let exit_status = match tokio::time::timeout(Duration::from_secs(5), process.wait()).await {
        Ok(result) => result?,
        Err(_) => {
            process.kill();
            process.wait().await?
        }
    };
    if matches!(output.stop_reason, StopReason::StreamClosed) && !exit_status.success() {
        let detail = extract_error_from_log(&instance.log_file_path());
        return Err(FactorioError::ProcessExitedUnsuccessfully {
            exit_code: exit_status.code(),
            detail,
        });
    }

    // Phase 2: run --benchmark 1 tick on the post-replay save to trigger on_load,
    // which fires afterReplay callbacks (on_init only runs during --run-replay).
    let mut bench_process = instance.spawn_benchmark(installed_save_path, 1)?;
    let bench_output = record_output(&mut bench_process, &mut log_file).await?;
    terminate_and_wait(&mut bench_process).await;

    let win_condition_not_completed = rules.replay_scripts.win_on_scenario_finished
        && !matches!(output.stop_reason, StopReason::ScriptExit);

    let max_msg_level = output.max_level.max(bench_output.max_level);
    let mut messages = output.messages;
    messages.extend(bench_output.messages);

    if win_condition_not_completed {
        let msg = "win_on_scenario_finished enabled but scenario never completed";
        messages.push(msg.to_string());
        log_line(&mut log_file, format!("VERIFICATION FAILED: {msg}"))?;
    }

    Ok(ReplayReport {
        max_msg_level,
        win_condition_not_completed,
        messages,
    })
}

fn log_line(log_file: &mut File, msg: impl std::fmt::Display) -> std::io::Result<()> {
    let ts = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f UTC");
    writeln!(log_file, "[{ts}] {msg}")
}

async fn terminate_and_wait(process: &mut FactorioProcess) {
    process.terminate();
    if tokio::time::timeout(Duration::from_secs(5), process.wait())
        .await
        .is_err()
    {
        process.kill();
        process.wait().await.ok();
    }
}

fn extract_error_from_log(log_path: &Path) -> Option<String> {
    use regex::Regex;
    use std::sync::LazyLock;
    // Factorio log: "   0.760 Error RunReplay.cpp:27: Error loading replay: ..."
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*[\d.]+ Error \S+: (.+)").unwrap());

    let content = std::fs::read_to_string(log_path).ok()?;
    content
        .lines()
        .rev()
        .find_map(|line| RE.captures(line).map(|c| c[1].to_string()))
}

fn copy_factorio_log(instance: &FactorioInstance, log_path: &Path) {
    let factorio_log = instance.log_file_path();
    if !factorio_log.exists() {
        return;
    }
    let dest_path = log_path.parent().unwrap().join("factorio-current.log");
    match std::fs::copy(&factorio_log, &dest_path) {
        Ok(_) => debug!("Copied factorio log to: {}", dest_path.display()),
        Err(e) => log::warn!("Failed to copy factorio log: {e}"),
    }
}

/// Why `record_output` stopped reading the process output.
enum StopReason {
    /// The replay script signaled exit; we terminated the process.
    ScriptExit,
    /// The watchdog fired: no messages within the timeout; we terminated the process.
    IdleTimeout,
    /// Stdout closed; the process ended on its own.
    StreamClosed,
}

/// returns when stdout closes.
struct RecordOutputResult {
    max_level: MsgLevel,
    stop_reason: StopReason,
    messages: Vec<String>,
}

async fn record_output(
    process: &mut FactorioProcess,
    log_file: &mut File,
) -> Result<RecordOutputResult, FactorioError> {
    let mut stream = msg_stream(process);

    let mut max_level = MsgLevel::Info;
    let mut messages = Vec::new();
    // Before game hour 2 the replay script only logs every 18000 ticks, so the
    // watchdog only tolerates replays above 18000/timeout UPS. Healthy replays
    // have been observed below 300 UPS (60s timeout) but not below 60 UPS.
    let timeout_duration = Duration::from_secs(
        std::env::var("REPLAY_IDLE_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(300),
    );
    let mut last_message_time = Instant::now();
    let mut stop_reason = StopReason::StreamClosed;

    loop {
        let time_since_last_msg = last_message_time.elapsed();
        let remaining_time = timeout_duration
            .checked_sub(time_since_last_msg)
            .unwrap_or(Duration::ZERO);

        tokio::select! {
            item = stream.next() => {
                match item {
                    Some(StreamItem::Message(msg)) => {
                        log_line(log_file, &msg)?;
                        max_level = max_level.max(msg.level);
                        if msg.level >= MsgLevel::Warn {
                            messages.push(msg.message.clone());
                        }
                        last_message_time = Instant::now();
                    }
                    Some(StreamItem::Exit(exit)) => {
                        log_line(log_file, &exit)?;
                        drop(stream);
                        process.terminate();
                        stop_reason = StopReason::ScriptExit;
                        break;
                    }
                    None => break,
                }
            }
            _ = sleep(remaining_time), if remaining_time > Duration::ZERO => {
                drop(stream);
                process.terminate();
                let msg = format!("No log messages produced for {}s, stopping replay", timeout_duration.as_secs());
                log_line(log_file, &msg)?;
                info!("{msg}");
                max_level = max_level.max(MsgLevel::Warn);
                messages.push(msg);
                stop_reason = StopReason::IdleTimeout;
                break;
            }
        }
    }

    if matches!(stop_reason, StopReason::ScriptExit) {
        info!("Replay finished");
    }

    Ok(RecordOutputResult {
        max_level,
        stop_reason,
        messages,
    })
}

enum StreamItem {
    Message(ReplayMsg),
    Exit(ExitSignal),
}

fn msg_stream(process: &mut FactorioProcess) -> Pin<Box<dyn Stream<Item = StreamItem> + '_>> {
    let mut reader = process.stdout_reader().unwrap();
    Box::pin(async_stream::stream! {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let line = line.trim_end();
                    if let Ok(exit) = ExitSignal::from_str(line) {
                        log::info!("{exit}");
                        yield StreamItem::Exit(exit);
                        break;
                    } else if let Ok(msg) = ReplayMsg::from_str(line) {
                        log::debug!("{msg}");
                        yield StreamItem::Message(msg);
                    } else {
                        log::debug!("{line}");
                    }
                }
                Err(_) => continue,
            }
        };
    })
}

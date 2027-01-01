use std::{
    path::PathBuf,
    process::Stdio,
};

use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::mpsc,
};

use crate::{FlmError, Result};

#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub java_executable: PathBuf,
    pub working_directory: PathBuf,
    pub main_class: String,
    pub classpath: Vec<PathBuf>,
    pub natives_directory: PathBuf,
    pub game_arguments: Vec<String>,
    pub minimum_memory_mb: u32,
    pub maximum_memory_mb: u32,
}

impl LaunchRequest {
    pub fn validate(&self) -> Result<()> {
        if !self.java_executable.is_file() {
            return Err(FlmError::InvalidInput(format!(
                "Java executable does not exist: {}",
                self.java_executable.display()
            )));
        }
        if !self.working_directory.is_dir() {
            return Err(FlmError::InvalidInput(format!(
                "Game directory does not exist: {}",
                self.working_directory.display()
            )));
        }
        if self.main_class.trim().is_empty() || self.classpath.is_empty() {
            return Err(FlmError::InvalidInput(
                "Main class and classpath are required".into(),
            ));
        }
        if self.minimum_memory_mb < 512
            || self.maximum_memory_mb < self.minimum_memory_mb
            || self.maximum_memory_mb > 131_072
        {
            return Err(FlmError::InvalidInput("Invalid JVM memory range".into()));
        }
        Ok(())
    }

    pub fn build_command(&self) -> Result<Command> {
        self.validate()?;
        let classpath = std::env::join_paths(&self.classpath)
            .map_err(|error| FlmError::InvalidInput(format!("Invalid classpath: {error}")))?;
        let mut command = Command::new(&self.java_executable);
        command
            .current_dir(&self.working_directory)
            .arg(format!("-Xms{}M", self.minimum_memory_mb))
            .arg(format!("-Xmx{}M", self.maximum_memory_mb))
            .arg("-XX:+UseG1GC")
            .arg(format!(
                "-Djava.library.path={}",
                self.natives_directory.display()
            ))
            .arg("-cp")
            .arg(classpath)
            .arg(&self.main_class)
            .args(&self.game_arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(command)
    }

    pub async fn spawn(&self, output: mpsc::UnboundedSender<ProcessOutput>) -> Result<GameProcess> {
        let mut command = self.build_command()?;
        let mut child = command
            .spawn()
            .map_err(|error| FlmError::Process(format!("Unable to start Minecraft: {error}")))?;
        let pid = child
            .id()
            .ok_or_else(|| FlmError::Process("Started game process has no PID".into()))?;

        if let Some(stdout) = child.stdout.take() {
            spawn_output_reader(stdout, OutputStream::Stdout, output.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_output_reader(stderr, OutputStream::Stderr, output);
        }

        Ok(GameProcess { pid, child })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone)]
pub struct ProcessOutput {
    pub stream: OutputStream,
    pub line: String,
}

fn spawn_output_reader<R>(
    stream: R,
    stream_kind: OutputStream,
    sender: mpsc::UnboundedSender<ProcessOutput>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if sender
                        .send(ProcessOutput {
                            stream: stream_kind,
                            line,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(error = %error, "Unable to read game process output");
                    break;
                }
            }
        }
    });
}

pub struct GameProcess {
    pub pid: u32,
    child: Child,
}

impl GameProcess {
    pub async fn wait(&mut self) -> Result<std::process::ExitStatus> {
        self.child
            .wait()
            .await
            .map_err(|error| FlmError::Process(format!("Unable to wait for game process: {error}")))
    }

    pub async fn kill(&mut self) -> Result<()> {
        #[cfg(windows)]
        {
            use std::{process::Command as StdCommand, os::windows::process::CommandExt};

            let status = StdCommand::new("taskkill")
                .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                .creation_flags(0x0800_0000)
                .status()
                .map_err(|error| FlmError::Process(format!("taskkill failed: {error}")))?;
            if !status.success() {
                return Err(FlmError::Process(format!(
                    "taskkill returned exit code {status}"
                )));
            }
        }
        #[cfg(not(windows))]
        {
            self.child
                .kill()
                .await
                .map_err(|error| FlmError::Process(format!("Unable to terminate game: {error}")))?;
        }
        Ok(())
    }
}

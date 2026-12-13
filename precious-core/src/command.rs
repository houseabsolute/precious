use crate::paths::{
    matcher::{Matcher, MatcherBuilder},
    utf8::{NonUtf8PathError, NonUtf8Source},
};
use anyhow::{Context, Result};
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use itertools::Itertools;
use log::{debug, info};
use mitsein::prelude::*;
use precious_helpers::exec::Exec;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    io::ErrorKind,
    num::NonZeroUsize,
    path::Path,
    str::FromStr,
    time::SystemTime,
};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub enum CommandType {
    #[serde(rename = "lint")]
    Lint,
    #[serde(rename = "tidy")]
    Tidy,
    #[serde(rename = "both")]
    Both,
}

impl CommandType {
    fn what(self) -> &'static str {
        match self {
            CommandType::Lint => "linter",
            CommandType::Tidy => "tidier",
            CommandType::Both => "linter/tidier",
        }
    }
}

impl fmt::Display for CommandType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CommandType::Lint => "lint",
            CommandType::Tidy => "tidy",
            CommandType::Both => "both",
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Invoke {
    #[serde(rename = "per-file")]
    PerFile,
    #[serde(rename = "per-file-or-dir")]
    PerFileOrDir(usize),
    #[serde(rename = "per-file-or-once")]
    PerFileOrOnce(usize),
    #[serde(rename = "per-dir")]
    PerDir,
    #[serde(rename = "per-dir-or-once")]
    PerDirOrOnce(usize),
    #[serde(rename = "once")]
    Once,
}

impl fmt::Display for Invoke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Invoke::PerFile => write!(f, r#"invoke = "per-file""#),
            Invoke::PerFileOrDir(n) => write!(f, "invoke.per-file-or-dir = {n}"),
            Invoke::PerFileOrOnce(n) => write!(f, "invoke.per-file-or-once = {n}"),
            Invoke::PerDir => write!(f, r#"invoke = "per-dir""#),
            Invoke::PerDirOrOnce(n) => write!(f, "invoke.per-dir-or-once = {n}"),
            Invoke::Once => write!(f, r#"invoke = "once""#),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActualInvoke {
    PerFile,
    PerDir,
    Once,
}

impl From<Invoke> for ActualInvoke {
    fn from(from: Invoke) -> ActualInvoke {
        match from {
            Invoke::PerFile | Invoke::PerFileOrDir(_) | Invoke::PerFileOrOnce(_) => {
                ActualInvoke::PerFile
            }
            Invoke::PerDir | Invoke::PerDirOrOnce(_) => ActualInvoke::PerDir,
            Invoke::Once => ActualInvoke::Once,
        }
    }
}

impl ActualInvoke {
    #[cfg(test)]
    fn as_invoke(self) -> Invoke {
        match self {
            ActualInvoke::PerFile => Invoke::PerFile,
            ActualInvoke::PerDir => Invoke::PerDir,
            ActualInvoke::Once => Invoke::Once,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub enum WorkingDir {
    Root,
    Dir,
    ChdirTo(Utf8PathBuf),
}

impl FromStr for WorkingDir {
    type Err = &'static str;

    fn from_str(from: &str) -> Result<WorkingDir, Self::Err> {
        match from {
            "root" => Ok(WorkingDir::Root),
            "dir" => Ok(WorkingDir::Dir),
            _ => Err("expected one of `root` or `dir`"),
        }
    }
}

impl fmt::Display for WorkingDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkingDir::Root => f.write_str(r#""root""#),
            WorkingDir::Dir => f.write_str(r#""dir""#),
            WorkingDir::ChdirTo(cd) => {
                f.write_str(r#"chdir-to = ""#)?;
                f.write_str(cd.as_str())?;
                f.write_str(r#"""#)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PathArgs {
    #[serde(rename = "file")]
    File,
    #[serde(rename = "dir")]
    Dir,
    #[serde(rename = "none")]
    None,
    #[serde(rename = "dot")]
    Dot,
    #[serde(rename = "absolute-file")]
    AbsoluteFile,
    #[serde(rename = "absolute-dir")]
    AbsoluteDir,
}

impl fmt::Display for PathArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PathArgs::File => r#""file""#,
            PathArgs::Dir => r#""dir""#,
            PathArgs::None => r#""none""#,
            PathArgs::Dot => r#""dot""#,
            PathArgs::AbsoluteFile => r#""absolute-file""#,
            PathArgs::AbsoluteDir => r#""absolute-dir""#,
        })
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
enum CommandError {
    #[error(
        "You cannot define a command which lints and tidies without lint-flags and/or tidy-flags"
    )]
    CommandWhichIsBothRequiresLintOrTidyFlags,

    #[error("The cmd must start with the name of an executable, but it is empty")]
    CmdIsEmpty,

    #[error("Cannot {method:} with the {command:} command, which is a {command_type:}")]
    CannotMethodWithCommand {
        method: &'static str,
        command: String,
        command_type: &'static str,
    },

    #[error("Path {path:} has no parent")]
    PathHasNoParent { path: String },

    #[error("Path {path:} should exist but it does not")]
    PathDoesNotExist { path: String },

    #[error("Path {path:} is not a regular file or a directory")]
    PathIsNotFileOrDir { path: String },
}

#[derive(Debug)]
#[allow(clippy::module_name_repetitions)]
pub struct Command {
    project_root: Utf8PathBuf,
    pub name: String,
    typ: CommandType,
    filter: Filter,
    invocation: Invocation,
    execution: Execution,
}

#[derive(Debug)]
struct Filter {
    includer: Matcher,
    include: Vec<String>,
    excluder: Matcher,
}

#[derive(Debug)]
struct Invocation {
    invoke: Invoke,
    working_dir: WorkingDir,
    path_args: PathArgs,
}

#[derive(Debug)]
struct Execution {
    cmd: Vec<String>,
    env: HashMap<String, String>,
    lint_flags: Option<Vec<String>>,
    tidy_flags: Option<Vec<String>>,
    path_flag: Option<String>,
    // The exit codes that are ok when tidying.
    ok_exit_codes: Vec<i32>,
    // The exit codes that are ok when linting. This is `ok_exit_codes` plus
    // `lint_failure_exit_codes`, because a lint failure is still a normal exit for a linter.
    lint_ok_exit_codes: Vec<i32>,
    lint_failure_exit_codes: HashSet<i32>,
    ignore_stderr: Vec<Regex>,
}

#[derive(Debug)]
pub struct CommandParams {
    pub project_root: Utf8PathBuf,
    pub name: String,
    pub typ: CommandType,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub invoke: Invoke,
    pub working_dir: WorkingDir,
    pub path_args: PathArgs,
    pub cmd: Vec<String>,
    pub env: HashMap<String, String>,
    pub lint_flags: Vec<String>,
    pub tidy_flags: Vec<String>,
    pub path_flag: String,
    pub ok_exit_codes: Vec<u8>,
    pub lint_failure_exit_codes: Vec<u8>,
    pub expect_stderr: bool,
    pub ignore_stderr: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub enum TidyOutcome {
    Unchanged,
    Changed,
    Unknown,
}

#[derive(Debug)]
pub struct LintOutcome {
    pub ok: bool,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
}

#[derive(Clone, Debug)]
struct PathMetadata {
    dir: Option<Utf8PathBuf>,
    path_map: HashMap<Utf8PathBuf, PathInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PathInfo {
    mtime: SystemTime,
    size: u64,
    hash: md5::Digest,
}

impl Command {
    pub fn new(params: CommandParams) -> Result<Command> {
        if params.cmd.first().is_none_or(String::is_empty) {
            return Err(CommandError::CmdIsEmpty.into());
        }

        if let CommandType::Both = params.typ {
            if params.lint_flags.is_empty() && params.tidy_flags.is_empty() {
                return Err(CommandError::CommandWhichIsBothRequiresLintOrTidyFlags.into());
            }
        }

        let ignore_stderr = if params.expect_stderr {
            let re = Regex::new(".*")
                .unwrap_or_else(|e| unreachable!("The '.*' regex should always compile: {}", e));
            vec![re]
        } else if params.ignore_stderr.is_empty() {
            vec![]
        } else {
            params
                .ignore_stderr
                .into_iter()
                .map(|i| {
                    Regex::new(&i).with_context(|| {
                        format!("Failed to compile ignore_stderr regex pattern {i}")
                    })
                })
                .collect::<Result<Vec<_>>>()?
        };

        let cmd = replace_root(&params.cmd, &params.project_root);
        let root = params.project_root.clone();
        Ok(Command {
            project_root: params.project_root,
            name: params.name.clone(),
            typ: params.typ,
            filter: Filter {
                includer: MatcherBuilder::new(&root)
                    .with(&params.include)
                    .with_context(|| {
                        format!(
                            r#"Failed to create include matcher for command "{}""#,
                            params.name
                        )
                    })?
                    .build()
                    .with_context(|| {
                        format!(
                            r#"Failed to build include matcher for command "{}""#,
                            params.name
                        )
                    })?,
                include: params.include,
                excluder: MatcherBuilder::new(&root)
                    .with(&params.exclude)
                    .with_context(|| {
                        format!(
                            r#"Failed to create exclude matcher for command "{}""#,
                            params.name
                        )
                    })?
                    .build()
                    .with_context(|| {
                        format!(
                            r#"Failed to build exclude matcher for command "{}""#,
                            params.name
                        )
                    })?,
            },
            invocation: Invocation {
                invoke: params.invoke,
                working_dir: params.working_dir,
                path_args: params.path_args,
            },
            execution: Execution {
                cmd,
                env: params.env,
                lint_flags: if params.lint_flags.is_empty() {
                    None
                } else {
                    Some(params.lint_flags)
                },
                tidy_flags: if params.tidy_flags.is_empty() {
                    None
                } else {
                    Some(params.tidy_flags)
                },
                path_flag: if params.path_flag.is_empty() {
                    None
                } else {
                    Some(params.path_flag)
                },
                ok_exit_codes: Self::unique_exit_codes(&params.ok_exit_codes, None),
                lint_ok_exit_codes: Self::unique_exit_codes(
                    &params.ok_exit_codes,
                    Some(&params.lint_failure_exit_codes),
                ),
                lint_failure_exit_codes: params
                    .lint_failure_exit_codes
                    .into_iter()
                    .map(i32::from)
                    .collect(),
                ignore_stderr,
            },
        })
    }

    fn unique_exit_codes(ok_exit_codes: &[u8], lint_failure_exit_codes: Option<&[u8]>) -> Vec<i32> {
        let unique_codes: HashSet<i32> = ok_exit_codes
            .iter()
            .merge(lint_failure_exit_codes.unwrap_or(&[]).iter())
            .map(|c| i32::from(*c))
            .collect();
        unique_codes.into_iter().collect()
    }

    // This returns a vec of vecs where each of the sub-vecs contains 1+
    // files. Each of those sub-vecs represents one invocation of the
    // program. The exact paths that are passed to that invocation are later
    // determined based on the command's `path-args` field.
    pub fn files_to_args_sets<'a>(
        &self,
        files: &'a Slice1<Utf8PathBuf>,
    ) -> Result<(Vec<Vec1<&'a Utf8Path>>, ActualInvoke)> {
        let files = self.filter_and_sort_files(files);
        if files.is_empty() {
            return Ok((vec![], self.invocation.invoke.into()));
        }
        let files = Vec1::try_from(files).expect("we already know this is a non-zero vec");

        match self.invocation.invoke {
            Invoke::PerFile => Ok(Self::handle_per_file(files)),
            Invoke::PerFileOrDir(n) => self.handle_per_file_or_dir(files, n),
            Invoke::PerFileOrOnce(n) => Ok(self.handle_per_file_or_once(files, n)),
            Invoke::PerDir => Self::handle_per_dir(&files),
            Invoke::PerDirOrOnce(n) => self.handle_per_dir_or_once(files, n),
            Invoke::Once => Ok(Self::handle_once(files)),
        }
    }

    fn filter_and_sort_files<'a>(&self, files: &'a Slice1<Utf8PathBuf>) -> Vec<&'a Utf8Path> {
        files
            .into_iter()
            .filter(|f| self.file_matches_rules(f))
            .sorted()
            .map(Utf8PathBuf::as_path)
            .collect::<Vec<_>>()
    }

    fn handle_per_file(files: Vec1<&Utf8Path>) -> (Vec<Vec1<&Utf8Path>>, ActualInvoke) {
        // Every file becomes its own one-element `Vec1`.
        (
            files.into_iter().map(|f| vec1![f]).collect(),
            ActualInvoke::PerFile,
        )
    }

    fn handle_per_file_or_dir<'a>(
        &self,
        files: Vec1<&'a Utf8Path>,
        n: usize,
    ) -> Result<(Vec<Vec1<&'a Utf8Path>>, ActualInvoke)> {
        let count = files.len();
        let threshold = NonZeroUsize::new(n).expect("this cannot be 0");

        if count < threshold {
            debug!(
                "Invoking {} once per file for {count} files, which is less than {n}.",
                self.name,
            );
            Ok((
                files.into_iter().map(|f| vec1![f]).collect(),
                ActualInvoke::PerFile,
            ))
        } else {
            debug!(
                "Invoking {} once per directory for {count} files, which is at least {n}.",
                self.name,
            );
            Ok((Self::files_by_dir(&files)?, ActualInvoke::PerDir))
        }
    }

    fn handle_per_file_or_once<'a>(
        &self,
        files: Vec1<&'a Utf8Path>,
        n: usize,
    ) -> (Vec<Vec1<&'a Utf8Path>>, ActualInvoke) {
        let count = files.len();
        let threshold = NonZeroUsize::new(n).expect("this cannot be 0");

        if count < threshold {
            debug!(
                "Invoking {} once per file for {count} files, which is less than {n}.",
                self.name,
            );
            (
                files.into_iter().map(|f| vec1![f]).collect(),
                ActualInvoke::PerFile,
            )
        } else {
            debug!(
                "Invoking {} once for all {count} files, which is at least {n}.",
                self.name,
            );
            (
                vec![Vec1::try_from(files).expect("we already know this is a non-zero vec")],
                ActualInvoke::Once,
            )
        }
    }

    fn handle_per_dir<'a>(
        files: &Slice1<&'a Utf8Path>,
    ) -> Result<(Vec<Vec1<&'a Utf8Path>>, ActualInvoke)> {
        // Every directory becomes a Vec of its files.
        Ok((Self::files_by_dir(files)?, ActualInvoke::PerDir))
    }

    fn handle_per_dir_or_once<'a>(
        &self,
        files: Vec1<&'a Utf8Path>,
        n: usize,
    ) -> Result<(Vec<Vec1<&'a Utf8Path>>, ActualInvoke)> {
        let files_by_dir = Self::files_by_dir(&files)?;
        let count = files_by_dir.len();
        if count < n {
            debug!(
                "Invoking {} once per directory because there are fewer than {n} directories.",
                self.name
            );
            Ok((files_by_dir, ActualInvoke::PerDir))
        } else {
            debug!(
                "Invoking {} once for all {count} directories, which is at least {n}.",
                self.name,
            );
            Ok((vec![files], ActualInvoke::Once))
        }
    }

    fn handle_once(files: Vec1<&Utf8Path>) -> (Vec<Vec1<&Utf8Path>>, ActualInvoke) {
        // All files in one Vec.
        (
            vec![Vec1::try_from(files).expect("we already know this is a non-zero vec")],
            ActualInvoke::Once,
        )
    }

    // This returns a `Vec` of `Vec`s, where the inner `Vec` contains all the files in a given
    // directory, and the outer `Vec` contains one element per directory.
    fn files_by_dir<'a>(files: &Slice1<&'a Utf8Path>) -> Result<Vec<Vec1<&'a Utf8Path>>> {
        let by_dir = Self::files_by_dir_hashmap(files)?;
        Ok(by_dir
            .into_iter()
            .sorted_by_key(|(k, _)| *k)
            .map(|(_, v)| v.into_iter1().sorted().collect1())
            .collect())
    }

    fn files_by_dir_hashmap<'a>(
        files: &Slice1<&'a Utf8Path>,
    ) -> Result<HashMap<&'a Utf8Path, Vec1<&'a Utf8Path>>> {
        let mut by_dir: HashMap<&Utf8Path, Vec1<&Utf8Path>> = HashMap::new();
        for f in files {
            let d = f.parent().ok_or_else(|| CommandError::PathHasNoParent {
                path: f.as_str().to_string(),
            })?;
            if let Some(v) = by_dir.get_mut(d) {
                v.push(*f);
            } else {
                by_dir.insert(d, vec1![*f]);
            }
        }
        Ok(by_dir)
    }

    pub fn tidy(
        &self,
        actual_invoke: ActualInvoke,
        files: &Slice1<&Utf8Path>,
    ) -> Result<Option<TidyOutcome>> {
        self.require_is_not_command_type("tidy", CommandType::Lint)?;

        if !self.should_act_on_files(actual_invoke, files)? {
            return Ok(None);
        }

        let path_metadata = self
            .maybe_path_metadata_for(actual_invoke, files)
            .with_context(|| {
                format!(
                    r#"Failed to collect path metadata for tidy command "{}""#,
                    self.name
                )
            })?;

        let in_dir = self.in_dir(files[0]).with_context(|| {
            format!(
                r#"Failed to determine working directory before running tidy command "{}""#,
                self.name
            )
        })?;
        let operating_on = self.operating_on(files, &in_dir).with_context(|| {
            format!(
                r#"Failed to prepare file arguments for tidy command "{}""#,
                self.name
            )
        })?;
        let (cmd, args) =
            self.cmd_and_args_for_exec(self.execution.tidy_flags.as_deref(), &operating_on);

        let exec = Exec::builder()
            .exe(&cmd)
            .args(args.iter().map(String::as_str).collect::<Vec<_>>())
            .num_paths(operating_on.len())
            .paths_have_flags(self.execution.path_flag.is_some())
            .env(self.execution.env.clone())
            .ok_exit_codes(&self.execution.ok_exit_codes)
            .ignore_stderr(self.execution.ignore_stderr.clone())
            .in_dir(&in_dir)
            .build();

        info!(
            "Tidying [{}] with {} in [{}] using command [{}]",
            file_summary_for_log(files),
            self.name,
            in_dir,
            exec.loggable_command,
        );
        exec.run()
            .with_context(|| format!(r#"Tidy command "{}" failed to execute"#, self.name))?;

        if let Some(pm) = path_metadata {
            if self.paths_were_changed(pm).with_context(|| {
                format!(
                    r#"Failed to determine if files were changed by tidy command "{}""#,
                    self.name
                )
            })? {
                return Ok(Some(TidyOutcome::Changed));
            }
            return Ok(Some(TidyOutcome::Unchanged));
        }
        Ok(Some(TidyOutcome::Unknown))
    }

    pub fn lint(
        &self,
        actual_invoke: ActualInvoke,
        files: &Slice1<&Utf8Path>,
    ) -> Result<Option<LintOutcome>> {
        self.require_is_not_command_type("lint", CommandType::Tidy)?;

        if !self.should_act_on_files(actual_invoke, files)? {
            return Ok(None);
        }

        let in_dir = self.in_dir(files[0]).with_context(|| {
            format!(
                r#"Failed to determine working directory before running lint command "{}""#,
                self.name
            )
        })?;
        let operating_on = self.operating_on(files, &in_dir).with_context(|| {
            format!(
                r#"Failed to prepare file arguments for lint command "{}""#,
                self.name
            )
        })?;

        let (cmd, args) =
            self.cmd_and_args_for_exec(self.execution.lint_flags.as_deref(), &operating_on);

        let exec = Exec::builder()
            .exe(&cmd)
            .args(args.iter().map(String::as_str).collect::<Vec<_>>())
            .num_paths(operating_on.len())
            .paths_have_flags(self.execution.path_flag.is_some())
            .env(self.execution.env.clone())
            .ok_exit_codes(&self.execution.lint_ok_exit_codes)
            .ignore_stderr(self.execution.ignore_stderr.clone())
            .in_dir(&in_dir)
            .build();

        info!(
            "Linting [{}] with {} in [{}] using command [{}]",
            file_summary_for_log(files),
            self.name,
            in_dir,
            exec.loggable_command,
        );

        let result = exec
            .run()
            .with_context(|| format!(r#"Lint command "{}" failed to execute"#, self.name))?;

        Ok(Some(LintOutcome {
            ok: !self
                .execution
                .lint_failure_exit_codes
                .contains(&result.exit_code),
            stdout: result.stdout,
            stderr: result.stderr,
        }))
    }

    fn require_is_not_command_type(
        &self,
        method: &'static str,
        not_allowed: CommandType,
    ) -> Result<()> {
        if not_allowed == self.typ {
            return Err(CommandError::CannotMethodWithCommand {
                method,
                command: self.name.clone(),
                command_type: self.typ.what(),
            }
            .into());
        }
        Ok(())
    }

    fn should_act_on_files(
        &self,
        actual_invoke: ActualInvoke,
        files: &Slice1<&Utf8Path>,
    ) -> Result<bool> {
        match actual_invoke {
            ActualInvoke::PerFile => {
                let f = &files[0];
                // This check isn't strictly necessary since we default to not
                // matching, but the debug output is helpful.
                if self.filter.excluder.path_matches(f, false) {
                    debug!("File {} is excluded for the {} command", f, self.name);
                    return Ok(false);
                }
                if self.filter.includer.path_matches(f, false) {
                    debug!("File {} is included for the {} command", f, self.name);
                    return Ok(true);
                }
            }
            ActualInvoke::PerDir => {
                let dir = files[0]
                    .parent()
                    .ok_or_else(|| CommandError::PathHasNoParent {
                        path: files[0].as_str().to_string(),
                    })?;
                for f in files {
                    if self.filter.excluder.path_matches(f, false) {
                        debug!("File {} is excluded for the {} command", f, self.name);
                        continue;
                    }
                    if self.filter.includer.path_matches(f, false) {
                        debug!(
                            "Directory {} is included for the {} command because it contains {} which is included",
                            dir,
                            self.name,
                            f,
                        );
                        return Ok(true);
                    }
                }
                debug!(
                    "Directory {} is not included in the {} command because none of its files are included",
                    dir,
                    self.name
                );
            }
            ActualInvoke::Once => {
                for f in files {
                    if self.filter.excluder.path_matches(f, false) {
                        debug!("File {} is excluded for the {} command", f, self.name);
                        continue;
                    }
                    if self.filter.includer.path_matches(f, false) {
                        debug!("File {} is included for the {} command", f, self.name);
                        return Ok(true);
                    }
                }
                debug!(
                    "The {} command will not run because none of the files in the list are included",
                    self.name,
                );
            }
        }

        // The default is to not match.
        Ok(false)
    }

    // This takes the list of files relevant to the command. That list comes
    // the filenames which were produced by the call to
    // `files_to_args_sets`. This turns those files into the actual paths to
    // be passed to the command, which is passed on the command's `PathArgs`
    // type. Those files are all relative to the _project root_. We may return
    // them as is (but sorted), or we may turn them paths relative to the
    // given directory. The given directory is the directory in which the
    // command will be run, and may not be the project root.
    fn operating_on(
        &self,
        files: &Slice1<&Utf8Path>,
        in_dir: &Utf8Path,
    ) -> Result<Vec<Utf8PathBuf>> {
        let (root, in_dir) = self.root_and_dir_for_relative_paths(in_dir);
        let (root, in_dir) = (root.as_path(), in_dir.as_path());

        match self.invocation.path_args {
            PathArgs::File => files
                .iter()
                .sorted()
                .map(|r| Self::path_relative_to(r, root, in_dir))
                .collect::<Result<Vec<_>>>(),
            PathArgs::Dir => Self::files_by_dir_hashmap(files)
                .context(r#"Failed to group files by directory for path-args = "dir""#)
                .and_then(|fm| {
                    fm.into_keys()
                        .sorted()
                        .map(|r| {
                            Self::path_relative_to(r, root, in_dir)
                                .map(|p| Self::with_leading_dot_slash(&p))
                        })
                        .collect::<Result<Vec<_>>>()
                }),
            PathArgs::None => Ok(vec![]),
            PathArgs::Dot => Ok(vec![Utf8PathBuf::from(".")]),
            PathArgs::AbsoluteFile => Ok(files
                .iter()
                .sorted()
                .map(|f| {
                    let mut abs = self.project_root.clone();
                    abs.push(f);
                    abs
                })
                .collect()),
            PathArgs::AbsoluteDir => Self::files_by_dir_hashmap(files)
                .context(r#"Failed to group files by directory for path-args = "absolute-dir""#)
                .map(|fm| {
                    fm.into_keys()
                        .map(|d| {
                            let mut abs = self.project_root.clone();
                            if d.components().count() != 0 {
                                abs.push(d);
                            }
                            abs
                        })
                        .sorted()
                        .collect()
                }),
        }
    }

    // Some tools, notably Go, require that relative directory paths start with
    // "./" (or "../"). Without that leading dot they treat a path like
    // "foo/bar" as a package name instead of a directory.
    fn with_leading_dot_slash(path: &Utf8Path) -> Utf8PathBuf {
        match path.components().next() {
            Some(Utf8Component::Normal(_)) => Utf8PathBuf::from("./").join(path),
            _ => path.to_path_buf(),
        }
    }

    // A `chdir-to` value can be a symlink or can contain `..`. The command runs in the real
    // directory that the value resolves to, so that is the directory the relative paths we pass to
    // it have to start from. We resolve the project root as well, so that the two paths have the
    // same form and can be compared. We do not resolve the file paths, because a file that is a
    // symlink should still be passed to the command by its own name.
    //
    // For the other `working-dir` values, the working directory is always made from the project
    // root and a file's path, so the text of the paths already lines up.
    fn root_and_dir_for_relative_paths(&self, in_dir: &Utf8Path) -> (Utf8PathBuf, Utf8PathBuf) {
        if matches!(self.invocation.working_dir, WorkingDir::ChdirTo(_)) {
            if let (Ok(root), Ok(dir)) = (
                self.project_root.canonicalize_utf8(),
                in_dir.canonicalize_utf8(),
            ) {
                return (root, dir);
            }
        }
        (self.project_root.clone(), in_dir.to_path_buf())
    }

    fn path_relative_to(
        path: &Utf8Path,
        root: &Utf8Path,
        in_dir: &Utf8Path,
    ) -> Result<Utf8PathBuf> {
        let mut abs = root.to_path_buf();
        abs.push(path);

        if let Some(diff) = pathdiff::diff_paths(&abs, in_dir) {
            if diff == std::path::Path::new("") {
                return Ok(Utf8PathBuf::from("."));
            }
            // Both inputs are already validated `Utf8Path`, so pathdiff's result is UTF-8 by
            // construction. The `try_from` is necessary because the OS-provided absolute-path
            // prefix that `pathdiff` may produce when bridging through `std::path::Path` is the
            // one component not yet UTF-8-validated.
            return Utf8PathBuf::try_from(diff).map_err(|e| {
                NonUtf8PathError {
                    raw: e.into_path_buf(),
                    source: NonUtf8Source::DerivedPath,
                }
                .into()
            });
        }

        Ok(path.to_path_buf())
    }

    // This takes the list of files relevant to the command. That list comes
    // the filenames which were produced by the call to
    // `files_to_args_sets`. Based on the command's `Invoke` type, it
    // determines what paths it should collect metadata for (which may be
    // none). This metadata is collected for tidy commands so we can determine
    // whether the command changed anything.
    fn maybe_path_metadata_for(
        &self,
        actual_invoke: ActualInvoke,
        files: &Slice1<&Utf8Path>,
    ) -> Result<Option<PathMetadata>> {
        match actual_invoke {
            // If it's invoked per file we know that we only have one file in
            // `files`.
            ActualInvoke::PerFile => Ok(Some(self.path_metadata_for(files[0])?)),
            // If it's invoked per dir we can look at the first file's
            // parent. All the files should have the same dir.
            ActualInvoke::PerDir => {
                let dir = files[0]
                    .parent()
                    .ok_or_else(|| CommandError::PathHasNoParent {
                        path: files[0].as_str().to_string(),
                    })?;
                Ok(Some(self.path_metadata_for(dir)?))
            }
            // If it's invoked once we would have to look at the entire
            // tree. That might be too expensive so we won't report a tidy
            // outcome in this case.
            ActualInvoke::Once => Ok(None),
        }
    }

    // Given a directory, this gets the metadata for all files in the
    // directory that match the command's include/exclude rules.
    fn path_metadata_for(&self, path: &Utf8Path) -> Result<PathMetadata> {
        let mut path_map = HashMap::new();
        let mut dir = None;
        let mut full_path = self.project_root.clone();
        full_path.push(path);

        if full_path.is_file() {
            let meta = Self::metadata_for_file(&full_path)
                .with_context(|| format!("Failed to get metadata for file {full_path}"))?;
            path_map.insert(full_path, meta);
        } else if full_path.is_dir() {
            // This has to be the absolute path. We read the directory again in
            // `paths_were_changed`, and a relative path would be resolved against the current
            // directory, not the project root. The entries from an absolute path are also
            // absolute, so they match the keys in `path_map`.
            dir = Some(full_path.clone());
            let entries = full_path
                .as_std_path()
                .read_dir()
                .with_context(|| format!("Failed to read directory {full_path}"))?;
            for file in self.matching_files_in(&full_path, entries)? {
                let meta = Self::metadata_for_file(&file)?;
                path_map.insert(file, meta);
            }
        } else if !full_path.exists() {
            return Err(CommandError::PathDoesNotExist {
                path: path.as_str().to_string(),
            }
            .into());
        } else {
            return Err(CommandError::PathIsNotFileOrDir {
                path: path.as_str().to_string(),
            }
            .into());
        }

        Ok(PathMetadata { dir, path_map })
    }

    // This returns the files in a directory that match the command's include/exclude rules. The
    // names are not required to be UTF-8 until we know that a file matches. A file that does not
    // match is never passed to the command, so its name does not matter.
    fn matching_files_in(&self, dir: &Utf8Path, entries: fs::ReadDir) -> Result<Vec<Utf8PathBuf>> {
        let mut files = vec![];
        for entry in entries {
            let raw = entry
                .with_context(|| format!("Failed to read directory entry from {dir}"))?
                .path();
            if !raw.is_file() || !self.raw_file_matches_rules(&raw) {
                continue;
            }
            let file = Utf8PathBuf::from_path_buf(raw).map_err(|raw| NonUtf8PathError {
                raw,
                source: NonUtf8Source::FilesystemWalk,
            })?;
            files.push(file);
        }
        Ok(files)
    }

    fn file_matches_rules(&self, file: &Utf8Path) -> bool {
        self.raw_file_matches_rules(file.as_std_path())
    }

    fn raw_file_matches_rules(&self, file: &Path) -> bool {
        if self.filter.excluder.raw_path_matches(file, false) {
            return false;
        }
        if self.filter.includer.raw_path_matches(file, false) {
            return true;
        }
        false
    }

    fn metadata_for_file(file: &Utf8Path) -> Result<PathInfo> {
        let meta = file
            .metadata()
            .with_context(|| format!("Failed to get metadata for file {file}"))?;
        let mtime = meta
            .modified()
            .with_context(|| format!("Failed to get modification time for file {file}"))?;
        let hash = md5::compute(
            fs::read(file)
                .with_context(|| format!("Failed to read file {file} for MD5 hashing"))?,
        );
        Ok(PathInfo {
            mtime,
            size: meta.len(),
            hash,
        })
    }

    fn cmd_and_args_for_exec(
        &self,
        flags: Option<&[String]>,
        paths: &[Utf8PathBuf],
    ) -> (String, Vec<String>) {
        let mut args = self.execution.cmd.clone();
        let cmd = self.exe_from_project_root(args.remove(0));

        if let Some(flags) = flags {
            for f in flags {
                args.push(f.clone());
            }
        }

        for p in paths {
            if let Some(pf) = &self.execution.path_flag {
                args.push(pf.clone());
            }
            args.push(p.as_str().to_string());
        }

        (cmd, args)
    }

    // An executable like `./node_modules/.bin/eslint` is relative to the project root, no matter
    // what directory the command runs in or what directory precious was run in. A bare name like
    // `eslint` is left alone so that it is looked up in `PATH`.
    fn exe_from_project_root(&self, exe: String) -> String {
        let path = Utf8Path::new(&exe);
        if path.is_relative() && path.components().count() > 1 {
            return self.project_root.join(path).into_string();
        }
        exe
    }

    // This is true when the command gets file paths as its arguments. With any other `path-args`
    // value, a failure cannot be tied to one file, even if only one file matched.
    pub(crate) fn is_given_file_paths(&self) -> bool {
        matches!(
            self.invocation.path_args,
            PathArgs::File | PathArgs::AbsoluteFile
        )
    }

    pub(crate) fn paths_summary(
        &self,
        actual_invoke: ActualInvoke,
        paths: &Slice1<&Utf8Path>,
    ) -> String {
        let all = paths
            .iter1()
            .sorted()
            .map(|p| p.as_str().to_string())
            .into_iter()
            .join(" ");
        if paths.len() <= NonZeroUsize::new(3).unwrap() {
            return all;
        }

        match actual_invoke {
            ActualInvoke::Once | ActualInvoke::PerDir => {
                let initial = paths.iter().sorted().take(2).map(|p| p.as_str()).join(" ");
                format!(
                    "{} files matching {}, starting with {}",
                    paths.len(),
                    self.filter.include.join(" "),
                    initial
                )
            }
            ActualInvoke::PerFile => format!("{} files: {}", paths.len(), all),
        }
    }

    fn paths_were_changed(&self, prev: PathMetadata) -> Result<bool> {
        for (prev_file, prev_meta) in &prev.path_map {
            debug!("Checking {prev_file} for changes");
            let current_meta = match prev_file.metadata() {
                Ok(m) => m,
                // If the file no longer exists the command must've deleted
                // it.
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("Failed to get metadata for file {prev_file}"))
                }
            };
            // If the mtime is unchanged we don't need to compare anything
            // else. Unfortunately there's no guarantee a command won't modify
            // the mtime even if it doesn't change the file's contents, so we
            // cannot assume anything was changed just because the mtime
            // changed. For example, Perl::Tidy does this :(
            let current_mtime = current_meta
                .modified()
                .with_context(|| format!("Failed to get modification time for file {prev_file}"))?;
            if prev_meta.mtime == current_mtime {
                continue;
            }

            // If the size changed we know the contents changed.
            if prev_meta.size != current_meta.len() {
                return Ok(true);
            }

            // Otherwise we need to compare the content hash.
            let current_hash = md5::compute(
                fs::read(prev_file)
                    .with_context(|| format!("Failed to read file {prev_file} for MD5 hashing"))?,
            );
            if prev_meta.hash != current_hash {
                return Ok(true);
            }
        }

        if let Some(dir) = prev.dir {
            let entries = match dir.as_std_path().read_dir() {
                Ok(rd) => rd,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
                Err(e) => return Err(e).with_context(|| format!("Failed to read directory {dir}")),
            };
            if self
                .matching_files_in(&dir, entries)?
                .iter()
                .any(|file| !prev.path_map.contains_key(file))
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub fn config_key(&self) -> String {
        format!("commands.{}", Self::maybe_toml_quote(&self.name))
    }

    fn maybe_toml_quote(name: &str) -> String {
        if name.contains(' ') {
            return format!(r#""{name}""#);
        }
        name.to_string()
    }

    fn in_dir(&self, file: &Utf8Path) -> Result<Utf8PathBuf> {
        match &self.invocation.working_dir {
            WorkingDir::Root => Ok(self.project_root.clone()),
            WorkingDir::Dir => {
                let mut abs = self.project_root.clone();
                abs.push(file);
                let parent = abs.parent().ok_or_else(|| CommandError::PathHasNoParent {
                    path: file.as_str().to_string(),
                })?;
                Ok(parent.to_path_buf())
            }
            WorkingDir::ChdirTo(cd) => {
                let mut dir = self.project_root.clone();
                dir.push(cd);
                Ok(dir)
            }
        }
    }

    pub fn config_debug(&self) -> String {
        format!(
            "{} | working-dir = {} | path-args = {}",
            self.invocation.invoke, self.invocation.working_dir, self.invocation.path_args
        )
    }
}

fn file_summary_for_log(files: &Slice1<&Utf8Path>) -> String {
    if files.len() <= NonZeroUsize::new(3).unwrap() {
        return files.iter().map(|p| p.as_str()).join(" ");
    }
    let first3 = files.iter().take(3).map(|p| p.as_str()).join(" ");
    format!("{} ... and {} more", first3, files.len().get() - 3)
}

fn replace_root(cmd: &[String], root: &Utf8Path) -> Vec<String> {
    cmd.iter()
        .map(|c| c.replace("$PRECIOUS_ROOT", root.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use camino::{Utf8Path, Utf8PathBuf};
    use precious_testhelper as testhelper;
    use pretty_assertions::assert_eq;
    use serial_test::{parallel, serial};
    use std::{env, fs, time};
    use test_case::test_case;
    use testhelper::TestHelper;

    fn matcher(globs: &[&str]) -> Result<Matcher> {
        MatcherBuilder::new("/").with(globs)?.build()
    }

    fn default_command() -> Command {
        Command {
            // These params will be ignored
            project_root: Utf8PathBuf::new(),
            name: String::new(),
            typ: CommandType::Lint,
            filter: Filter {
                includer: matcher(&[]).unwrap(),
                include: vec![],
                excluder: matcher(&[]).unwrap(),
            },
            invocation: Invocation {
                invoke: Invoke::PerFile,
                working_dir: WorkingDir::Root,
                path_args: PathArgs::File,
            },
            execution: Execution {
                cmd: vec![],
                env: HashMap::new(),
                lint_flags: None,
                tidy_flags: None,
                path_flag: None,
                ok_exit_codes: vec![],
                lint_ok_exit_codes: vec![],
                lint_failure_exit_codes: HashSet::new(),
                ignore_stderr: vec![],
            },
        }
    }

    fn cwd_utf8() -> Utf8PathBuf {
        Utf8PathBuf::try_from(env::current_dir().unwrap()).expect("cwd is valid UTF-8")
    }

    #[test]
    #[parallel]
    fn files_to_args_sets_per_file() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFile;
        command.filter.includer = matcher(&["**/*.go"])?;

        let files: Vec1<Utf8PathBuf> = vec1!["foo.go", "test/foo.go", "bar.go", "subdir/baz.go"]
            .into_iter1()
            .map(Utf8PathBuf::from)
            .collect1();
        let bar = Utf8PathBuf::from("bar.go");
        let foo = Utf8PathBuf::from("foo.go");
        let baz = Utf8PathBuf::from("subdir/baz.go");
        let test_foo = Utf8PathBuf::from("test/foo.go");
        assert_eq!(
            command.files_to_args_sets(&files)?,
            (
                vec![
                    vec1![bar.as_path()],
                    vec1![foo.as_path()],
                    vec1![baz.as_path()],
                    vec1![test_foo.as_path()],
                ],
                ActualInvoke::PerFile,
            ),
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn files_to_args_sets_per_file_or_dir() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFileOrDir(3);
        command.filter.includer = matcher(&["**/*.go"])?;

        let files: Vec1<Utf8PathBuf> = vec1!["foo.go", "test/foo.go", "bar.go", "subdir/baz.go"]
            .into_iter1()
            .map(Utf8PathBuf::from)
            .collect1();
        let bar = Utf8PathBuf::from("bar.go");
        let foo = Utf8PathBuf::from("foo.go");
        let baz = Utf8PathBuf::from("subdir/baz.go");
        let test_foo = Utf8PathBuf::from("test/foo.go");
        let two_files = Slice1::try_from_slice(&(*files)[0..2]).unwrap();
        assert_eq!(
            command.files_to_args_sets(two_files)?,
            (
                vec![vec1![foo.as_path()], vec1![test_foo.as_path()],],
                ActualInvoke::PerFile,
            ),
            "with two paths invoke is PerFile",
        );
        assert_eq!(
            command.files_to_args_sets(&files)?,
            (
                vec![
                    vec1![bar.as_path(), foo.as_path()],
                    vec1![baz.as_path()],
                    vec1![test_foo.as_path()],
                ],
                ActualInvoke::PerDir,
            ),
            "with four paths invoke is PerDir",
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn files_to_args_sets_per_file_or_once() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFileOrOnce(3);
        command.filter.includer = matcher(&["**/*.go"])?;

        let files: Vec1<Utf8PathBuf> = vec1!["foo.go", "test/foo.go", "bar.go", "subdir/baz.go"]
            .into_iter1()
            .map(Utf8PathBuf::from)
            .collect1();
        let bar = Utf8PathBuf::from("bar.go");
        let foo = Utf8PathBuf::from("foo.go");
        let baz = Utf8PathBuf::from("subdir/baz.go");
        let test_foo = Utf8PathBuf::from("test/foo.go");
        let two_files: &Slice1<Utf8PathBuf> =
            unsafe { Slice1::from_slice_unchecked(&(*files)[0..2]) };
        assert_eq!(
            command.files_to_args_sets(two_files)?,
            (
                vec![vec1![foo.as_path()], vec1![test_foo.as_path()],],
                ActualInvoke::PerFile,
            ),
            "with 2 paths invoke is PerFile",
        );
        assert_eq!(
            command.files_to_args_sets(&files)?,
            (
                vec![vec1![
                    bar.as_path(),
                    foo.as_path(),
                    baz.as_path(),
                    test_foo.as_path()
                ]],
                ActualInvoke::Once,
            ),
            "with four paths invoke is Once",
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn files_to_args_sets_per_dir() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerDir;
        command.filter.includer = matcher(&["**/*.go"])?;

        let files: Vec1<Utf8PathBuf> = vec1!["foo.go", "test/foo.go", "bar.go", "subdir/baz.go"]
            .into_iter1()
            .map(Utf8PathBuf::from)
            .collect1();
        let bar = Utf8PathBuf::from("bar.go");
        let foo = Utf8PathBuf::from("foo.go");
        let baz = Utf8PathBuf::from("subdir/baz.go");
        let test_foo = Utf8PathBuf::from("test/foo.go");
        assert_eq!(
            command.files_to_args_sets(&files)?,
            (
                vec![
                    vec1![bar.as_path(), foo.as_path()],
                    vec1![baz.as_path()],
                    vec1![test_foo.as_path()],
                ],
                ActualInvoke::PerDir,
            ),
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn files_to_args_sets_per_dir_or_once() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerDirOrOnce(3);
        command.filter.includer = matcher(&["**/*.go"])?;

        let files: Vec1<Utf8PathBuf> = vec1!["foo.go", "test/foo.go", "bar.go", "subdir/baz.go"]
            .into_iter1()
            .map(Utf8PathBuf::from)
            .collect1();
        let bar = Utf8PathBuf::from("bar.go");
        let foo = Utf8PathBuf::from("foo.go");
        let baz = Utf8PathBuf::from("subdir/baz.go");
        let test_foo = Utf8PathBuf::from("test/foo.go");
        let two_files: &Slice1<Utf8PathBuf> =
            unsafe { Slice1::from_slice_unchecked(&(*files)[0..2]) };
        assert_eq!(
            command.files_to_args_sets(two_files)?,
            (
                vec![vec1![foo.as_path()], vec1![test_foo.as_path()],],
                ActualInvoke::PerDir,
            ),
            "with 2 paths invoke is PerDir",
        );
        assert_eq!(
            command.files_to_args_sets(&files)?,
            (
                vec![vec1![
                    bar.as_path(),
                    foo.as_path(),
                    baz.as_path(),
                    test_foo.as_path()
                ]],
                ActualInvoke::Once,
            ),
            "with four paths invoke is Once",
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn files_to_args_sets_once() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::Once;
        command.filter.includer = matcher(&["**/*.go"])?;

        let files: Vec1<Utf8PathBuf> = vec1!["foo.go", "test/foo.go", "bar.go", "subdir/baz.go"]
            .into_iter1()
            .map(Utf8PathBuf::from)
            .collect1();
        let bar = Utf8PathBuf::from("bar.go");
        let foo = Utf8PathBuf::from("foo.go");
        let baz = Utf8PathBuf::from("subdir/baz.go");
        let test_foo = Utf8PathBuf::from("test/foo.go");
        assert_eq!(
            command.files_to_args_sets(&files)?,
            (
                vec![vec1![
                    bar.as_path(),
                    foo.as_path(),
                    baz.as_path(),
                    test_foo.as_path(),
                ]],
                ActualInvoke::Once,
            ),
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn require_is_not_command_type_with_lint_command() -> Result<()> {
        let mut command = default_command();
        command.typ = CommandType::Lint;

        assert!(command
            .require_is_not_command_type("lint", CommandType::Tidy)
            .is_ok());
        assert_eq!(
            command
                .require_is_not_command_type("tidy", CommandType::Lint)
                .unwrap_err()
                .downcast::<CommandError>()
                .unwrap(),
            CommandError::CannotMethodWithCommand {
                method: "tidy",
                command: command.name,
                command_type: "linter",
            },
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn require_is_not_command_type_with_tidy_command() -> Result<()> {
        let mut command = default_command();
        command.typ = CommandType::Tidy;

        assert!(command
            .require_is_not_command_type("tidy", CommandType::Lint)
            .is_ok());
        assert_eq!(
            command
                .require_is_not_command_type("lint", CommandType::Tidy)
                .unwrap_err()
                .downcast::<CommandError>()
                .unwrap(),
            CommandError::CannotMethodWithCommand {
                method: "lint",
                command: command.name,
                command_type: "tidier",
            },
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn require_is_not_command_type_with_both_command() -> Result<()> {
        let mut command = default_command();
        command.typ = CommandType::Both;

        assert!(command
            .require_is_not_command_type("tidy", CommandType::Lint)
            .is_ok());
        assert!(command
            .require_is_not_command_type("lint", CommandType::Tidy)
            .is_ok());

        Ok(())
    }

    #[test]
    #[parallel]
    fn should_act_on_files_invoke_per_file() -> Result<()> {
        let mut command = default_command();
        command.project_root = Utf8PathBuf::from("/foo/bar");
        command.name = String::from("Test");
        command.typ = CommandType::Lint;
        command.filter.includer = matcher(&["**/*.go", "!this/file.go"])?;
        command.filter.excluder = matcher(&["foo/**/*", "!foo/some/file.go", "baz/bar/**/quux/*"])?;

        let include = [
            "something.go",
            "dir/foo.go",
            ".foo.go",
            "bar/foo/x.go",
            "foo/some/file.go",
        ];
        for i in include.iter().map(Utf8PathBuf::from) {
            let name = i.clone();
            assert!(
                command.should_act_on_files(ActualInvoke::PerFile, &vec1![i.as_path()])?,
                "{}",
                name,
            );
        }

        let exclude = [
            "this/file.go",
            "something.pl",
            "dir/foo.pl",
            "foo/bar.go",
            "baz/bar/anything/here/quux/file.go",
        ];
        for e in exclude.iter().map(Utf8PathBuf::from) {
            let name = e.clone();
            assert!(
                !command.should_act_on_files(ActualInvoke::PerFile, &vec1![e.as_path()])?,
                "{}",
                name,
            );
        }

        Ok(())
    }

    #[test]
    #[parallel]
    fn should_act_on_files_invoke_per_dir() -> Result<()> {
        let mut command = default_command();
        command.project_root = Utf8PathBuf::from("/foo/bar");
        command.name = String::from("Test");
        command.typ = CommandType::Lint;
        command.filter.includer = matcher(&["**/*.go", "!this/file.go"])?;
        command.filter.excluder = matcher(&["foo/**/*", "!foo/some/file.go", "baz/bar/**/quux/*"])?;
        command.invocation.invoke = Invoke::PerDir;
        command.invocation.path_args = PathArgs::Dir;

        let include = [
            vec1!["foo.go", "README.md"],
            vec1!["dir/foo/foo.pl", "dir/foo/file.go"],
            vec1!["dir/some.go", "dir/some.rs"],
            vec1!["foo/some/file.go", "foo/excluded.go"],
        ];
        for i in &include {
            let files: Vec1<&Utf8Path> = i.iter1().map(Utf8Path::new).collect1();
            assert!(
                command.should_act_on_files(ActualInvoke::PerDir, &files)?,
                "{}",
                i.join(", ")
            );
        }

        let exclude = [
            vec1!["foo/bar.go", "foo/baz.go"],
            vec1!["baz/bar/foo/quux/file.go", "baz/bar/foo/quux/other.go"],
            vec1!["dir/foo.pl", "dir/file.txt"],
            vec1!["this/file.go", "foo/excluded.go"],
        ];
        for e in &exclude {
            let files: Vec1<&Utf8Path> = e.iter1().map(Utf8Path::new).collect1();
            assert!(
                !command.should_act_on_files(ActualInvoke::PerDir, &files)?,
                "{}",
                e.join(", ")
            );
        }

        Ok(())
    }

    #[test]
    #[parallel]
    fn should_act_on_files_invoke_once() -> Result<()> {
        let mut command = default_command();
        command.project_root = Utf8PathBuf::from("/foo/bar");
        command.name = String::from("Test");
        command.typ = CommandType::Lint;
        command.filter.includer = matcher(&["**/*.go", "!this/file.go"])?;
        command.filter.excluder = matcher(&["foo/**/*", "!foo/some/file.go", "baz/bar/**/quux/*"])?;
        command.invocation.invoke = Invoke::Once;

        let include = [
            [".", "foo.go", "README.md"],
            ["dir/foo", "dir/foo/foo.pl", "dir/foo/file.go"],
            [".", "foo/bar.go", "foo/some/file.go"],
        ];
        for i in &include {
            let dir = Utf8PathBuf::from(i[0]);
            let files: Vec1<&Utf8Path> = i[1..].iter().map(Utf8Path::new).try_collect1().unwrap();
            let name = dir.clone();
            assert!(
                command.should_act_on_files(ActualInvoke::Once, &files)?,
                "{}",
                name
            );
        }

        let exclude = [
            ["foo", "foo/bar.go", "foo/baz.go"],
            [
                "baz/bar/foo/quux",
                "baz/bar/foo/quux/file.go",
                "baz/bar/foo/quux/other.go",
            ],
            ["dir", "dir/foo.pl", "dir/file.txt"],
            [".", "this/file.go", "foo/also/excluded.go"],
        ];
        for e in &exclude {
            let dir = Utf8PathBuf::from(e[0]);
            let files: Vec1<&Utf8Path> = e[1..].iter().map(Utf8Path::new).try_collect1().unwrap();
            let name = dir.clone();
            assert!(
                !command.should_act_on_files(ActualInvoke::Once, &files)?,
                "{}",
                name
            );
        }

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_file_in_project_root() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::File;

        let file1 = Utf8Path::new("file1");
        assert_eq!(
            command.operating_on(&vec1![file1], &command.project_root)?,
            vec![file1],
        );

        let file2 = Utf8Path::new("subdir/file2");
        assert_eq!(
            command.operating_on(&vec1![file2], &command.project_root)?,
            vec![file2],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_file_in_subdir() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::File;

        let mut in_dir = command.project_root.clone();
        in_dir.push("subdir");
        let file = Utf8Path::new("subdir/file");
        assert_eq!(
            command.operating_on(&vec1![file], &in_dir)?,
            vec![Utf8PathBuf::from("file")],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_dir_in_project_root() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::Dir;

        let files = vec1![Utf8Path::new("file1"), Utf8Path::new("subdir/file2")];
        assert_eq!(
            command.operating_on(&files, &command.project_root)?,
            vec![Utf8PathBuf::from("."), Utf8PathBuf::from("./subdir")],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_dir_in_subdir() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::Dir;

        let files = vec1![
            Utf8Path::new("subdir/file1"),
            Utf8Path::new("subdir/more/file2")
        ];
        let mut in_dir = command.project_root.clone();
        in_dir.push("subdir");
        assert_eq!(
            command.operating_on(&files, &in_dir)?,
            vec![Utf8PathBuf::from("."), Utf8PathBuf::from("./more")],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_dir_outside_working_dir() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::Dir;

        let files = vec1![
            Utf8Path::new("subdir/file1"),
            Utf8Path::new("other/file2"),
            Utf8Path::new("file3")
        ];
        let mut in_dir = command.project_root.clone();
        in_dir.push("subdir");
        assert_eq!(
            command.operating_on(&files, &in_dir)?,
            vec![
                Utf8PathBuf::from(".."),
                Utf8PathBuf::from("../other"),
                Utf8PathBuf::from("."),
            ],
            "paths above the working directory keep their leading \"..\"",
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_absolute_file() -> Result<()> {
        let cwd = cwd_utf8();
        let mut command = default_command();
        command.project_root = cwd.clone();
        command.invocation.path_args = PathArgs::AbsoluteFile;

        let mut file1 = cwd.clone();
        file1.push("file1");
        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("file1")], &command.project_root)?,
            vec![file1],
        );

        let mut file1 = cwd;
        file1.push("subdir/file2");
        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("subdir/file2")], &command.project_root)?,
            vec![file1],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_absolute_file_in_dir() -> Result<()> {
        let cwd = cwd_utf8();
        let mut command = default_command();
        command.project_root = cwd.clone();
        command.invocation.path_args = PathArgs::AbsoluteFile;

        let mut in_dir = command.project_root.clone();
        in_dir.push("subdir");

        let mut file1 = cwd.clone();
        file1.push("file1");
        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("file1")], &in_dir)?,
            vec![file1],
        );

        let mut file1 = cwd;
        file1.push("subdir/file2");
        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("subdir/file2")], &in_dir)?,
            vec![file1],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_absolute_dir_in_project_root() -> Result<()> {
        let cwd = cwd_utf8();
        let mut command = default_command();
        command.project_root = cwd.clone();
        command.invocation.path_args = PathArgs::AbsoluteDir;

        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("file1")], &command.project_root)?,
            vec![cwd.clone()],
        );

        let mut subdir = cwd;
        subdir.push("subdir");
        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("subdir/file2")], &command.project_root)?,
            vec![subdir],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_absolute_dir_in_dir() -> Result<()> {
        let cwd = cwd_utf8();
        let mut command = default_command();
        command.project_root = cwd.clone();
        command.invocation.path_args = PathArgs::AbsoluteDir;

        let mut in_dir = command.project_root.clone();
        in_dir.push("subdir");

        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("file1")], &in_dir)?,
            vec![cwd.clone()],
        );

        let mut subdir = cwd;
        subdir.push("subdir");
        assert_eq!(
            command.operating_on(&vec1![Utf8Path::new("subdir/file2")], &in_dir)?,
            vec![subdir],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_dot_in_project_root() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::Dot;

        let files = vec1![Utf8Path::new("file1"), Utf8Path::new("subdir/file2")];
        assert_eq!(
            command.operating_on(&files, &command.project_root)?,
            vec![Utf8PathBuf::from(".")],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_dot_in_dir() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::Dot;

        let mut in_dir = command.project_root.clone();
        in_dir.push("subdir");

        let files = vec1![Utf8Path::new("file1"), Utf8Path::new("subdir/file2")];
        assert_eq!(
            command.operating_on(&files, &in_dir)?,
            vec![Utf8PathBuf::from(".")],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_none_in_project_root() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::None;

        let files = vec1![Utf8Path::new("file1"), Utf8Path::new("subdir/file2")];
        let expect: Vec<Utf8PathBuf> = vec![];
        assert_eq!(command.operating_on(&files, &command.project_root)?, expect);

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_path_args_none_in_dir() -> Result<()> {
        let mut command = default_command();
        command.invocation.path_args = PathArgs::None;

        let mut in_dir = command.project_root.clone();
        in_dir.push("subdir");

        let files = vec1![Utf8Path::new("file1"), Utf8Path::new("subdir/file2")];
        let expect: Vec<Utf8PathBuf> = vec![];
        assert_eq!(command.operating_on(&files, &in_dir)?, expect);

        Ok(())
    }

    #[test]
    #[parallel]
    fn maybe_path_metadata_for_per_file() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFile;
        command.filter.includer = MatcherBuilder::new("/").with(&["**/*.rs"])?.build()?;

        let helper = TestHelper::new()?.with_git_repo()?;
        let mut file = helper.git_root();
        file.push("src/bar.rs");
        let files = vec1![file.as_path()];
        let metadata = command
            .maybe_path_metadata_for(ActualInvoke::PerFile, &files)?
            .unwrap_or_else(|| unreachable!("Should always have metadata with Invoke::PerFile"));
        assert!(metadata.path_map.contains_key(&file));

        Ok(())
    }

    #[test]
    #[parallel]
    fn maybe_path_metadata_for_per_dir() -> Result<()> {
        // The matchers need the same root as the paths they check. On Windows, a matcher rooted
        // at "/" panics when it is given an absolute path like `C:\...`.
        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.git_root();
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFile;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.filter.excluder = MatcherBuilder::new(&root)
            .with(&["**/can_ignore.rs"])?
            .build()?;

        let mut dir = helper.git_root();
        dir.push("src");
        let files = vec1![dir.as_path()];
        let metadata = command
            .maybe_path_metadata_for(ActualInvoke::PerFile, &files)?
            .unwrap_or_else(|| unreachable!("Should always have metadata with Invoke::PerFile"));
        let expect_files = ["bar.rs", "main.rs", "module.rs"];
        for name in expect_files {
            let mut file = dir.clone();
            file.push(name);
            assert!(metadata.path_map.contains_key(&file), "contains {file}");
        }
        assert_eq!(metadata.path_map.len(), expect_files.len());
        assert_eq!(metadata.dir, Some(dir));

        Ok(())
    }

    #[test]
    #[parallel]
    fn maybe_path_metadata_for_once() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::Once;

        let cwd = cwd_utf8();
        let files = vec1![cwd.as_path()];
        assert!(command
            .maybe_path_metadata_for(ActualInvoke::Once, &files)?
            .is_none());

        Ok(())
    }

    #[test]
    #[parallel]
    fn paths_were_not_changed_when_only_mtime_changes() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFile;
        command.filter.includer = MatcherBuilder::new("/").with(&["**/*.rs"])?.build()?;
        command.filter.excluder = MatcherBuilder::new("/")
            .with(&["**/can_ignore.rs"])?
            .build()?;

        let helper = TestHelper::new()?.with_git_repo()?;
        let mut file = helper.git_root();
        file.push("src/main.rs");
        let files = vec1![file.as_path()];

        let prev = command.maybe_path_metadata_for(ActualInvoke::PerFile, &files)?;
        assert!(prev.is_some());
        assert!(!command.paths_were_changed(prev.clone().unwrap())?);

        let tomorrow = time::SystemTime::now()
            .checked_add(time::Duration::new(86400, 0))
            .unwrap();
        fs::set_times(
            &file,
            fs::FileTimes::new()
                .set_accessed(tomorrow)
                .set_modified(tomorrow),
        )?;
        assert!(!command.paths_were_changed(prev.unwrap())?);

        Ok(())
    }

    #[test]
    #[parallel]
    fn paths_were_changed_when_size_changes() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFile;
        command.filter.includer = MatcherBuilder::new("/").with(&["**/*.rs"])?.build()?;
        command.filter.excluder = MatcherBuilder::new("/")
            .with(&["**/can_ignore.rs"])?
            .build()?;

        let helper = TestHelper::new()?.with_git_repo()?;
        let mut file = helper.git_root();
        file.push("src/main.rs");
        let files = vec1![file.as_path()];

        let prev = command.maybe_path_metadata_for(ActualInvoke::PerFile, &files)?;
        assert!(prev.is_some());
        assert!(!command.paths_were_changed(prev.clone().unwrap())?);

        helper.write_file(&file, "new content that is longer than the old content")?;
        assert!(command.paths_were_changed(prev.unwrap())?);

        Ok(())
    }

    #[test]
    #[parallel]
    fn paths_were_changed_when_content_changes() -> Result<()> {
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerFile;
        command.filter.includer = MatcherBuilder::new("/").with(&["**/*.rs"])?.build()?;
        command.filter.excluder = MatcherBuilder::new("/")
            .with(&["**/can_ignore.rs"])?
            .build()?;

        let helper = TestHelper::new()?.with_git_repo()?;
        let mut file = helper.git_root();
        file.push("src/main.rs");
        let files = vec1![file.as_path()];

        let prev = command.maybe_path_metadata_for(ActualInvoke::PerFile, &files)?;
        assert!(prev.is_some());
        assert!(!command.paths_were_changed(prev.clone().unwrap())?);

        // This needs to be the same size as the old content.
        let new_content = fs::read_to_string(&file)?.chars().rev().collect::<String>();
        helper.write_file(&file, &new_content)?;

        assert!(command.paths_were_changed(prev.unwrap())?);

        Ok(())
    }

    #[test]
    #[parallel]
    fn paths_were_changed_when_dir_has_new_file() -> Result<()> {
        // The matchers need the same root as the paths they check. On Windows, a matcher rooted
        // at "/" panics when it is given an absolute path like `C:\...`.
        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.git_root();
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerDir;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.filter.excluder = MatcherBuilder::new(&root)
            .with(&["**/can_ignore.rs"])?
            .build()?;

        let git_root = helper.git_root();
        let all_files = helper.all_files();
        let mut files = vec![];
        for path in &all_files {
            if path.starts_with("src/")
                && path.extension() == Some("rs")
                && path.ancestors().count() == 3
            {
                let mut file = git_root.clone();
                file.push(path);
                files.push(file);
            }
        }

        let files = Vec1::try_from(
            files
                .iter()
                .map(camino::Utf8PathBuf::as_path)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let prev = command.maybe_path_metadata_for(ActualInvoke::PerDir, &files)?;
        assert!(prev.is_some());
        let prev = prev.unwrap();
        assert_eq!(
            prev.path_map.len(),
            3,
            "excluded files are not in the path map",
        );
        assert!(!command.paths_were_changed(prev.clone())?);

        let mut file = git_root;
        file.push("src/new.rs");
        fs::write(&file, "a new file")?;
        assert!(command.paths_were_changed(prev)?);

        Ok(())
    }

    // The command runs in the real directory that `chdir-to` resolves to. The path args have to be
    // relative to that directory, not to the text of the `chdir-to` value.
    #[cfg(unix)]
    #[test]
    #[parallel]
    fn operating_on_with_chdir_to_symlink() -> Result<()> {
        let helper = TestHelper::new()?;
        helper.write_file("deep/nested/pkg/a.txt", "a")?;
        helper.write_file("other/b.txt", "b")?;
        let root = helper.git_root();
        std::os::unix::fs::symlink("deep/nested/pkg", root.join("pkg"))?;

        let mut command = default_command();
        command.project_root = root;
        command.invocation.path_args = PathArgs::File;
        command.invocation.working_dir = WorkingDir::ChdirTo(Utf8PathBuf::from("pkg"));

        let files = vec1![
            Utf8Path::new("deep/nested/pkg/a.txt"),
            Utf8Path::new("other/b.txt"),
        ];
        let in_dir = command.in_dir(files[0])?;
        assert_eq!(
            command.operating_on(&files, &in_dir)?,
            vec![
                Utf8PathBuf::from("a.txt"),
                Utf8PathBuf::from("../../../other/b.txt"),
            ],
        );

        Ok(())
    }

    #[test]
    #[parallel]
    fn operating_on_with_chdir_to_with_dot_dot() -> Result<()> {
        let helper = TestHelper::new()?;
        helper.write_file("deep/nested/pkg/a.txt", "a")?;
        helper.write_file("other/b.txt", "b")?;
        helper.write_file("sub/c.txt", "c")?;

        let mut command = default_command();
        command.project_root = helper.git_root();
        command.invocation.path_args = PathArgs::File;
        command.invocation.working_dir =
            WorkingDir::ChdirTo(Utf8PathBuf::from("sub/../deep/nested/pkg"));

        let files = vec1![
            Utf8Path::new("deep/nested/pkg/a.txt"),
            Utf8Path::new("other/b.txt"),
        ];
        let in_dir = command.in_dir(files[0])?;
        assert_eq!(
            command.operating_on(&files, &in_dir)?,
            vec![
                Utf8PathBuf::from("a.txt"),
                Utf8PathBuf::from("../../../other/b.txt"),
            ],
        );

        Ok(())
    }

    // We must read a symlink's metadata the same way before and after the command runs. If one
    // read follows the link and the other does not, the link always looks like it changed.
    #[cfg(unix)]
    #[test]
    #[parallel]
    fn paths_were_changed_is_false_for_unchanged_symlink_in_dir() -> Result<()> {
        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.git_root();
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerDir;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.filter.excluder = MatcherBuilder::new(&root).build()?;

        helper.write_file("other/real.rs", "some content that is longer than a link")?;
        // The link and its target must have different mtimes, or we would not notice which one
        // we read. Files created right after each other can get the same mtime.
        fs::File::options()
            .write(true)
            .open(root.join("other/real.rs"))?
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_hours(1))?;
        let dir = root.join("src");
        let link = dir.join("link.rs");
        std::os::unix::fs::symlink("../other/real.rs", &link)?;

        // With per-dir invocation, we look at the directory that contains the files we are given.
        let files = vec1![link.as_path()];
        let prev = command
            .maybe_path_metadata_for(ActualInvoke::PerDir, &files)?
            .unwrap();
        assert!(prev.path_map.contains_key(&link), "contains {link}");
        assert!(!command.paths_were_changed(prev)?);

        Ok(())
    }

    #[test]
    #[parallel]
    fn paths_were_changed_when_dir_has_file_deleted() -> Result<()> {
        // The matchers need the same root as the paths they check. On Windows, a matcher rooted
        // at "/" panics when it is given an absolute path like `C:\...`.
        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.git_root();
        let mut command = default_command();
        command.invocation.invoke = Invoke::PerDir;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.filter.excluder = MatcherBuilder::new(&root)
            .with(&["**/can_ignore.rs"])?
            .build()?;

        let git_root = helper.git_root();
        let all_files = helper.all_files();
        let mut files = vec![];
        for path in &all_files {
            if path.starts_with("src/")
                && path.extension() == Some("rs")
                && path.ancestors().count() == 3
            {
                let mut file = git_root.clone();
                file.push(path);
                files.push(file);
            }
        }

        let files = Vec1::try_from(
            files
                .iter()
                .map(camino::Utf8PathBuf::as_path)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let prev = command.maybe_path_metadata_for(ActualInvoke::PerDir, &files)?;
        assert!(prev.is_some());
        let prev = prev.unwrap();
        assert_eq!(
            prev.path_map.len(),
            3,
            "excluded files are not in the path map",
        );
        assert!(!command.paths_were_changed(prev.clone())?);

        fs::remove_file(files.last())?;
        assert!(command.paths_were_changed(prev)?);

        Ok(())
    }

    // A `cmd` like `./bin/tool` is relative to the project root. That holds no matter which directory
    // the command runs in, and no matter which directory precious itself was run in. The tests run
    // with the crate directory as the current directory, which is never the project root here.
    #[cfg(unix)]
    #[test_case(WorkingDir::Root; "working-dir = root")]
    #[test_case(WorkingDir::Dir; "working-dir = dir")]
    #[test_case(WorkingDir::ChdirTo(Utf8PathBuf::from("src")); "working-dir.chdir-to = src")]
    // This writes a script and then runs it. If a test in another thread forks while the script is
    // open for writing, the child holds the file open and running it fails with "Text file busy".
    #[serial]
    fn relative_cmd_is_resolved_from_project_root(working_dir: WorkingDir) -> Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.precious_root();

        helper.write_file("bin/tool", "#!/bin/sh\necho from-tool\n")?;
        fs::set_permissions(root.join("bin/tool"), fs::Permissions::from_mode(0o755))?;

        let mut command = default_command();
        command.project_root = root.clone();
        command.name = "tool".to_string();
        command.typ = CommandType::Lint;
        command.invocation.invoke = Invoke::PerFile;
        command.invocation.working_dir = working_dir;
        command.invocation.path_args = PathArgs::File;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.execution.cmd = vec!["./bin/tool".to_string()];
        command.execution.ok_exit_codes = vec![0];
        command.execution.lint_ok_exit_codes = vec![0];

        let files = Vec1::try_from(vec![Utf8Path::new("src/main.rs")])
            .expect("the list of files is not empty");
        let outcome = command
            .lint(ActualInvoke::PerFile, &files)?
            .expect("the command includes src/main.rs");
        assert!(outcome.ok, "lint command exits 0");
        assert_eq!(
            outcome.stdout.as_deref().map(str::trim_end),
            Some("from-tool"),
            "ran the executable found relative to the project root",
        );

        Ok(())
    }

    // The other tests in this group use an empty project root and absolute paths, which is not
    // how precious calls these methods. In a real run the project root is set and the paths are
    // relative to it.
    #[test]
    #[parallel]
    fn tidy_per_dir_is_unchanged_when_command_changes_nothing() -> Result<()> {
        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.precious_root();

        let mut command = default_command();
        command.project_root = root.clone();
        command.name = "noop".to_string();
        command.typ = CommandType::Tidy;
        command.invocation.invoke = Invoke::PerDir;
        command.invocation.path_args = PathArgs::Dir;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.execution.cmd = vec!["true".to_string()];
        command.execution.ok_exit_codes = vec![0];

        let files = helper
            .all_files()
            .into_iter()
            .filter(|p| {
                p.starts_with("src/") && p.extension() == Some("rs") && p.ancestors().count() == 3
            })
            .collect::<Vec<_>>();
        let files = Vec1::try_from(files.iter().map(Utf8PathBuf::as_path).collect::<Vec<_>>())
            .expect("the test repo has .rs files in src/");

        assert_eq!(
            command.tidy(ActualInvoke::PerDir, &files)?,
            Some(TidyOutcome::Unchanged),
            "a per-dir tidy command that changes nothing is reported as unchanged",
        );

        Ok(())
    }

    // A per-dir tidy command reads the directory to see whether the command changed anything. A
    // file that the command does not match is not part of that check, so its name must not matter.
    //
    // The default macOS filesystems refuse to create a file with a non-UTF-8 name.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[parallel]
    fn tidy_per_dir_ignores_non_utf8_filename_that_does_not_match() -> Result<()> {
        use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.precious_root();
        fs::write(
            root.as_std_path()
                .join("src")
                .join(OsStr::from_bytes(b"data\xff.bin")),
            "not a rust file",
        )?;

        let mut command = default_command();
        command.project_root = root.clone();
        command.name = "noop".to_string();
        command.typ = CommandType::Tidy;
        command.invocation.invoke = Invoke::PerDir;
        command.invocation.path_args = PathArgs::Dir;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.execution.cmd = vec!["true".to_string()];
        command.execution.ok_exit_codes = vec![0];

        let files = Vec1::try_from(vec![Utf8Path::new("src/main.rs")])
            .expect("the list of files is not empty");

        assert_eq!(
            command.tidy(ActualInvoke::PerDir, &files)?,
            Some(TidyOutcome::Unchanged),
            "the file with the non-UTF-8 name does not match the command, so it is ignored",
        );

        Ok(())
    }

    // Without an executable there is nothing to run. This has to be an error when the command is
    // created and not a panic when it is run.
    #[test_case(vec![]; "empty list")]
    #[test_case(vec![String::new()]; "empty string")]
    #[test_case(vec![String::new(), "--flag".to_string()]; "empty string and a flag")]
    #[parallel]
    fn empty_cmd_is_an_error(cmd: Vec<String>) {
        let params = CommandParams {
            project_root: Utf8PathBuf::from("/"),
            name: "empty".to_string(),
            typ: CommandType::Lint,
            include: vec!["**/*.rs".to_string()],
            exclude: vec![],
            invoke: Invoke::PerFile,
            working_dir: WorkingDir::Root,
            path_args: PathArgs::File,
            cmd,
            env: HashMap::new(),
            lint_flags: vec![],
            tidy_flags: vec![],
            path_flag: String::new(),
            ok_exit_codes: vec![0],
            lint_failure_exit_codes: vec![],
            expect_stderr: false,
            ignore_stderr: vec![],
        };
        let err = Command::new(params).unwrap_err();
        assert_eq!(
            err.downcast_ref::<CommandError>(),
            Some(&CommandError::CmdIsEmpty),
            "unexpected error: {err:#}",
        );
    }

    // A path can be something other than a regular file or a directory, like a socket or a FIFO.
    // We cannot tell whether a tidy command changed one of those, so this has to be a clear error.
    #[cfg(unix)]
    #[test]
    #[parallel]
    fn tidy_errors_on_path_that_is_not_a_file_or_dir() -> Result<()> {
        use std::os::unix::net::UnixListener;

        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.precious_root();
        let _socket = UnixListener::bind(root.join("src/socket.rs"))?;

        let mut command = default_command();
        command.project_root = root.clone();
        command.name = "noop".to_string();
        command.typ = CommandType::Tidy;
        command.invocation.invoke = Invoke::PerFile;
        command.invocation.path_args = PathArgs::File;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.execution.cmd = vec!["true".to_string()];
        command.execution.ok_exit_codes = vec![0];

        let files = Vec1::try_from(vec![Utf8Path::new("src/socket.rs")])
            .expect("the list of files is not empty");

        let err = command
            .tidy(ActualInvoke::PerFile, &files)
            .expect_err("a socket cannot be tidied");
        assert!(
            format!("{err:#}").contains("src/socket.rs is not a regular file or a directory"),
            "unexpected error: {err:#}",
        );

        Ok(())
    }

    // A file that matches the command would be passed to it, and we cannot do that when its name
    // is not UTF-8. The error has to include the raw bytes of the name.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[parallel]
    fn tidy_per_dir_errors_on_non_utf8_filename_that_matches() -> Result<()> {
        use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

        let helper = TestHelper::new()?.with_git_repo()?;
        let root = helper.precious_root();
        let bad_file = root
            .as_std_path()
            .join("src")
            .join(OsStr::from_bytes(b"data\xff.rs"));
        fs::write(&bad_file, "// a rust file")?;

        let mut command = default_command();
        command.project_root = root.clone();
        command.name = "noop".to_string();
        command.typ = CommandType::Tidy;
        command.invocation.invoke = Invoke::PerDir;
        command.invocation.path_args = PathArgs::Dir;
        command.filter.includer = MatcherBuilder::new(&root).with(&["**/*.rs"])?.build()?;
        command.execution.cmd = vec!["true".to_string()];
        command.execution.ok_exit_codes = vec![0];

        let files = Vec1::try_from(vec![Utf8Path::new("src/main.rs")])
            .expect("the list of files is not empty");

        let err = command
            .tidy(ActualInvoke::PerDir, &files)
            .expect_err("a matching file with a non-UTF-8 name is an error");
        assert_eq!(
            err.downcast_ref::<NonUtf8PathError>(),
            Some(&NonUtf8PathError {
                raw: bad_file,
                source: NonUtf8Source::FilesystemWalk,
            }),
            "unexpected error: {err:#}",
        );

        Ok(())
    }

    #[test_case(
        ActualInvoke::Once,
        &["**/*.go"],
        slice1!["foo.go"],
        "foo.go";
        "invoke = once with one path"
    )]
    #[test_case(
        ActualInvoke::Once,
        &["**/*.go"],
        slice1!["foo.go", "bar.go"],
        "bar.go foo.go";
        "invoke = once with two paths"
    )]
    #[test_case(
        ActualInvoke::Once,
        &["**/*.go"],
        slice1!["foo.go", "bar.go", "baz.go"],
        "bar.go baz.go foo.go";
        "invoke = once with three paths"
    )]
    #[test_case(
        ActualInvoke::Once,
        &["**/*.go"],
        slice1!["foo.go", "bar.go", "baz.go", "quux.go"],
        "4 files matching **/*.go, starting with bar.go baz.go";
        "invoke = once with four paths"
    )]
    #[test_case(
        ActualInvoke::Once,
        &["**/*.go", "!food.go"],
        slice1!["foo.go", "bar.go", "baz.go", "quux.go"],
        "4 files matching **/*.go !food.go, starting with bar.go baz.go";
        "invoke = once with four paths and two includes"
    )]
    #[test_case(
        ActualInvoke::PerDir,
        &["**/*.go"],
        slice1!["foo.go"],
        "foo.go";
        "invoke = dir with one path"
    )]
    #[test_case(
        ActualInvoke::PerDir,
        &["**/*.go"],
        slice1!["foo.go", "bar.go"],
        "bar.go foo.go";
        "invoke = dir with two paths"
    )]
    #[test_case(
        ActualInvoke::PerDir,
        &["**/*.go"],
        slice1!["foo.go", "bar.go", "baz.go"],
        "bar.go baz.go foo.go";
        "invoke = dir with three paths"
    )]
    #[test_case(
        ActualInvoke::PerDir,
        &["**/*.go"],
        slice1!["foo.go", "bar.go", "baz.go", "quux.go"],
        "4 files matching **/*.go, starting with bar.go baz.go";
        "invoke = dir with four paths"
    )]
    #[test_case(
        ActualInvoke::PerDir,
        &["**/*.go", "!food.go"],
        slice1!["foo.go", "bar.go", "baz.go", "quux.go"],
        "4 files matching **/*.go !food.go, starting with bar.go baz.go";
        "invoke = dir with four paths and two includes"
    )]
    #[test_case(
        ActualInvoke::PerFile,
        &["**/*.go", "!food.go"],
        slice1!["foo.go"],
        "foo.go";
        "invoke = file"
    )]
    #[parallel]
    fn paths_summary(
        actual_invoke: ActualInvoke,
        include: &[&str],
        paths: &Slice1<&str>,
        expect: &str,
    ) {
        let mut command = default_command();
        command.name = String::from("Test");
        command.invocation.invoke = actual_invoke.as_invoke();
        command.filter.include = include
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let paths: Vec1<&Utf8Path> = paths.iter1().map(Utf8Path::new).collect1();
        assert_eq!(&command.paths_summary(actual_invoke, &paths), expect);
    }
}

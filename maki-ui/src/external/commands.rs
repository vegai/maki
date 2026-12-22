use std::path::PathBuf;

use color_eyre::Result;
use color_eyre::eyre::{bail, eyre};
use maki_lua::UiReply;
use maki_providers::model::EXTERNAL_PREFIX;
use maki_storage::id::MakiId;
use maki_storage::sessions::NATIVE_AGENT;
use shell_words::split;
use tokio::sync::oneshot;

use super::{App, CODE, HISTORY_ONLY, READ, ReviewMode, SessionState};
use crate::components::Action;
use crate::components::command::{
    AGENT_COMMAND, BuiltinCommand, COMPACT_COMMAND, CONTEXT_COMMAND, CliCommands, MODEL_COMMAND,
    NEW_COMMAND, ParsedCommand, PluginAccess, requires_native_model,
};

const AGENT_USAGE: &str = "Use /agent <name> [read|code]";
const REVIEW_FIRST: &str = "Choose changes with /review first";
const CLOSE: &str = "/close";
const TOOLS: &str = "/tools";
const HANDOFF: &str = "/handoff";
const REVIEW: &str = "/review";
const CLI_COMMANDS: &[BuiltinCommand] = &[
    command(CLOSE, "Close this tab", 0),
    command(TOOLS, "Jump to the latest turn’s tools", 0),
    command(
        HANDOFF,
        "Preview mode context or clear it with /handoff clear",
        1,
    ),
];

const REVIEW_COMMANDS: &[BuiltinCommand] = &[
    command(
        REVIEW,
        "Browse revisions or review selected files",
        usize::MAX,
    ),
    command("/apply", "Review and apply proposed changes", usize::MAX),
    command("/discard", "Dismiss a revision", 1),
];

const fn command(name: &'static str, description: &'static str, max_args: usize) -> BuiltinCommand {
    BuiltinCommand {
        name,
        description,
        max_args,
        bang: false,
        plugin_access: PluginAccess::UserOnly,
    }
}

pub enum Command {
    New,
    ChangeDirectory(PathBuf),
    FirstPrompt {
        session: MakiId,
        version: u64,
    },
    SwitchMode(MakiId),
    Cycle(bool),
    Close,
    Agents,
    Native,
    Focus(MakiId),
    Number(usize),
    Open {
        name: String,
        profile: String,
    },
    Models,
    Model {
        spec: String,
        reply: Option<oneshot::Sender<UiReply>>,
    },
    Configure {
        id: &'static str,
        value: String,
        reply: Option<oneshot::Sender<UiReply>>,
    },
    Reviews,
    Review {
        revision: String,
        paths: Vec<String>,
        mode: ReviewMode,
    },
    Discard(String),
}

impl Command {
    pub(crate) fn agent(args: &str) -> Result<Self> {
        let words = split(args)?;
        match words.as_slice() {
            [] => Ok(Self::Agents),
            [arg] if arg == NATIVE_AGENT => Ok(Self::Native),
            [arg] if arg.starts_with(EXTERNAL_PREFIX) => Ok(Self::model(arg.clone())),
            [arg] if let Ok(number) = arg.parse() => Ok(Self::Number(number)),
            [name, ..] if name.starts_with('/') => bail!(AGENT_USAGE),
            [name] => Ok(Self::Open {
                name: name.clone(),
                profile: READ.into(),
            }),
            [name, profile] if matches!(profile.as_str(), READ | CODE) => Ok(Self::Open {
                name: name.clone(),
                profile: profile.clone(),
            }),
            _ => bail!(AGENT_USAGE),
        }
    }

    pub(crate) fn model(spec: String) -> Self {
        Self::Model { spec, reply: None }
    }

    pub(crate) fn resolve_alias(&mut self, resolve: impl FnOnce(&str) -> Option<String>) {
        if let Self::Model { spec, .. } = self
            && !spec.starts_with(EXTERNAL_PREFIX)
            && let Some(selector) = resolve(spec)
        {
            *spec = selector;
        }
    }
}

impl SessionState {
    pub(crate) fn cli_commands(&self) -> Option<CliCommands> {
        let cli = self.as_cli()?;
        if cli.agent.is_some() && self.cli_identity().is_some_and(|id| id.profile == CODE) {
            Some(&[CLI_COMMANDS, REVIEW_COMMANDS])
        } else {
            Some(&[CLI_COMMANDS])
        }
    }
}

impl App {
    pub(crate) fn cli_command(&mut self, cmd: &ParsedCommand) -> Result<Option<Vec<Action>>> {
        if !self.is_cli() {
            return Ok(None);
        }
        let external = |command| Ok(Some(vec![Action::External(command)]));
        let name = cmd.name.as_str();
        let args = &cmd.args;
        match name {
            TOOLS => self.show_tools(),
            COMPACT_COMMAND => self.compact(args.clone())?,
            HANDOFF => self.handoff(args)?,
            CONTEXT_COMMAND if args.is_empty() => self.state.cli_mut().notice = self.cli_context(),
            CONTEXT_COMMAND => bail!("The CLI manages its context window"),
            "/yolo" if self.is_cli_history() => bail!(HISTORY_ONLY),
            name if requires_native_model(name) => bail!("{name} needs a native model"),
            NEW_COMMAND => return external(Command::New),
            CLOSE => return external(Command::Close),
            AGENT_COMMAND => return external(Command::agent(args)?),
            MODEL_COMMAND if !args.is_empty() && !args.contains('/') => {
                return external(Command::Configure {
                    id: "model",
                    value: args.clone(),
                    reply: None,
                });
            }
            REVIEW | "/apply" | "/discard" => return external(self.review_command(name, args)?),
            _ => return Ok(None),
        }
        Ok(Some(Vec::new()))
    }

    pub(crate) fn cli_context(&self) -> String {
        self.usage()
            .and_then(super::usage_summary)
            .unwrap_or_else(|| "No usage reported".into())
    }

    fn review_command(&mut self, name: &str, args: &str) -> Result<Command> {
        Ok(match name {
            "/apply" if args.is_empty() => self
                .state
                .cli_mut()
                .review
                .offer
                .take()
                .ok_or_else(|| eyre!(REVIEW_FIRST))?,
            "/discard" if args.is_empty() => {
                let Some(Command::Review { revision, .. }) = &self.state.cli().review.offer else {
                    bail!(REVIEW_FIRST);
                };
                Command::Discard(revision.clone())
            }
            "/discard" => Command::Discard(args.to_owned()),
            REVIEW if args.is_empty() => Command::Reviews,
            _ => {
                let mut words = split(args)?.into_iter();
                let revision = words
                    .next()
                    .ok_or_else(|| eyre!("Select a revision with {name} ID"))?;
                Command::Review {
                    revision,
                    paths: words.collect(),
                    mode: if name == "/apply" {
                        ReviewMode::Apply
                    } else {
                        ReviewMode::Inspect
                    },
                }
            }
        })
    }
}

use super::tui::{LoadedHost, discover_commands};
use color_eyre::Result;
use color_eyre::eyre::{bail, eyre};
use maki_agent::external::Descriptor;
use maki_agent::permissions::PermissionManager;
use maki_providers::Timeouts;
use maki_storage::StateDir;
use maki_ui::OpenSession;
use maki_ui::app::AppServices;
use maki_ui::external::{self, Handoff, Project, Selection};
use std::io::{self, BufRead, IsTerminal};
use std::sync::Arc;

use crate::cli::Cli;
use crate::interrupt::Interrupt;

pub(super) fn history_only(
    tab: &OpenSession,
    cli: &Cli,
    interactive: bool,
    cwd: &str,
) -> Result<bool> {
    let Some(meta) = &tab.session.meta.external else {
        return Ok(false);
    };
    if !interactive || !tab.claim.is_locked() || tab.session.cwd != cwd {
        return Ok(true);
    }
    if cli
        .agent_profile
        .as_ref()
        .is_some_and(|profile| profile != &meta.identity.profile)
    {
        bail!("The selected profile differs from the saved session");
    }
    Ok(meta.status == "imported")
}

pub(super) fn history(tab: OpenSession, cli: &Cli) -> Result<()> {
    if cli.print
        || cli.initial_prompt.is_some()
        || (!io::stdin().is_terminal() && !io::stdin().lock().fill_buf()?.is_empty())
    {
        bail!("this external session is history only. Start a fresh session to send a prompt");
    }
    external::history(&tab)
}

pub(super) async fn run(
    cli: &Cli,
    (host, config, warnings): &mut LoadedHost,
    agents: Vec<Descriptor>,
    selection: Selection,
    storage: &StateDir,
    permissions: Arc<PermissionManager>,
) -> Result<Option<Handoff>> {
    let interrupt = Interrupt::install();
    let services = AppServices::from_host(
        host,
        storage,
        &config.ui,
        config.storage.input_history_size,
        discover_commands(cli.no_commands || cli.print, &permissions.cwd()),
    );
    let project = Project {
        services: &services,
        permissions,
        agents,
        instructions: &config.agent.instructions,
        policy: &config.provider.model_policy,
        timeouts: Timeouts::from(&config.provider),
        max_log_bytes: config.storage.max_log_bytes,
    };
    let result = if cli.print
        && let Selection::Start {
            tab, name, initial, ..
        } = selection
    {
        let prompt = initial
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| eyre!("--print requires a prompt or stdin"))?;
        project
            .print(*tab, &name, prompt, interrupt.stop())
            .await
            .map(|()| None)
    } else {
        project
            .interactive(
                host,
                selection,
                super::sanitize_warnings(warnings),
                interrupt.stop(),
                cli.exit_on_done,
            )
            .await
    };
    interrupt.exit_if_caught();
    result
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use maki_storage::StateDir;
    use maki_storage::sessions::ExternalMeta;
    use maki_ui::OpenSession;
    use tempfile::tempdir;
    use test_case::test_case;

    use super::history_only;
    use crate::cli::Cli;

    const PROJECT: &str = "/project";
    const COMPLETED: &str = "completed";

    #[test_case(true, PROJECT, COMPLETED, false; "use_saved_model")]
    #[test_case(false, PROJECT, COMPLETED, true; "noninteractive")]
    #[test_case(true, "/elsewhere", COMPLETED, true; "different_directory")]
    #[test_case(true, PROJECT, "imported", true; "imported_history")]
    fn continue_external(interactive: bool, cwd: &str, status: &str, history: bool) {
        let dir = tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_owned());
        let mut tab = OpenSession::fresh("@plugin/model", PROJECT, &storage);
        tab.session.meta.external = Some(ExternalMeta {
            status: status.into(),
            ..Default::default()
        });
        let cli = Cli::parse_from(["maki", "-c"]);
        assert_eq!(history_only(&tab, &cli, interactive, cwd).unwrap(), history);
    }
}

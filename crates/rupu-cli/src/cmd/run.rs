//! `rupu run <agent> [prompt]` — one-shot agent run.
//!
//! Wires together: paths → agent loader → config layering → permission
//! resolution → workspace upsert → auth backend → provider factory →
//! `rupu_agent::run_agent`. Prints a one-line summary on success.
//!
use crate::cmd::ui::{LiveViewMode, UiPrefs};
use crate::paths;
use crate::standalone_run_metadata::{
    metadata_path_for_run, write_metadata, StandaloneRunMetadata,
};
use clap::{Args as ClapArgs, Parser};
use rupu_agent::{load_agent_in, resolve_mode};
use rupu_runtime::WorkerKind;
use rupu_tools::{PermissionMode, PermissionPolicy, PromptAnswer, PromptRequest, Prompter};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tracing::warn;
use ulid::Ulid;

#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Agent name (matches an `agents/*.md` file).
    pub agent: String,
    /// Exact installed global definition and registered execution-project proof.
    #[arg(long, hide = true)]
    pub exact_agent_definition: Option<String>,
    /// Optional target reference, e.g. `github:owner/repo#42`.
    /// See `docs/scm.md#target-syntax` for the full grammar.
    /// Distinguished from `prompt` by parsing as a RunTarget.
    pub target: Option<String>,
    /// Optional initial user message. Defaults to "go" if omitted. Leading
    /// `/skill` tokens (`/pdf summarize it`) invoke those skills: their
    /// instructions go ahead of the rest of the prompt.
    pub prompt: Option<String>,
    /// Explicit prompt flag (takes precedence over the positional `prompt`).
    /// Use this when the prompt should not be confused with a target string.
    #[arg(long = "prompt")]
    pub prompt_flag: Option<String>,
    /// Override permission mode (`ask` | `bypass` | `readonly`).
    #[arg(long)]
    pub mode: Option<String>,
    /// Don't render tokens as they arrive; show each response once it is
    /// complete. The request still streams on the wire, so long responses
    /// can't hit the request timeout.
    #[arg(long)]
    pub no_stream: bool,
    /// Control live output density (`focused` | `full`).
    #[arg(long, value_enum)]
    pub view: Option<LiveViewMode>,
    /// For `<platform>:<owner>/<repo>` targets: clone into this
    /// directory instead of the default `./<repo>/`. The directory
    /// must not already exist (refuse-by-default — pass an explicit
    /// path you own), except on `--continue`, which reuses the original
    /// run's checkout there. Mutually exclusive with `--tmp`.
    #[arg(long, value_name = "PATH", conflicts_with = "tmp")]
    pub into: Option<std::path::PathBuf>,
    /// For `<platform>:<owner>/<repo>` targets: clone into a
    /// temporary directory that is auto-deleted on exit. Useful for
    /// one-shot agents that produce findings without modifying the
    /// repo. Mutually exclusive with `--into`.
    #[arg(long, conflicts_with = "into")]
    pub tmp: bool,
    /// Pre-assign the run id (so a caller can reference the run before it starts).
    #[arg(long)]
    pub run_id: Option<String>,
    /// The run's codename, minted by the coordinator that launched it (a
    /// placed unit, a CP launch). Internal; replaces the `RUPU_CODENAME`
    /// environment variable, which is still read for one release.
    #[arg(long, hide = true, value_name = "CODENAME", value_parser = parse_codename)]
    pub codename: Option<rupu_codename::Codename>,
    /// Join a message space (spec F1a): its directory — an agentiflow's run
    /// dir (`<global>/agentiflows/<id>`), whose pool unit the run then is,
    /// or another run's `messages/` dir, whose child the run is. Set by the
    /// run that launches this one; not for direct use. Needs
    /// `--participant`. `--fleet-run-dir` is its old spelling.
    #[arg(
        long,
        alias = "fleet-run-dir",
        hide = true,
        value_name = "PATH",
        requires = "participant"
    )]
    pub message_space: Option<std::path::PathBuf>,
    /// This run's address in the message space (its inbox, the author of
    /// what it writes, the owner of its claims). Needs `--message-space`.
    /// `--fleet-participant` is its old spelling.
    #[arg(
        long,
        alias = "fleet-participant",
        hide = true,
        value_name = "ID",
        requires = "message_space"
    )]
    pub participant: Option<String>,
    /// Findings contract for this run (`full` | `summary`), overriding the
    /// agent's `findingsProfile`. A placed workflow unit's coordinator
    /// passes its step's resolved profile this way.
    #[arg(long, value_name = "PROFILE", value_parser = parse_findings_profile)]
    pub findings_profile: Option<rupu_coverage::FindingProfile>,
    /// OpenAI Daybreak `cyber` access program for this run: `standard`,
    /// `daybreak_blue`, or `daybreak_red`. Overrides the agent's `cyber:`
    /// frontmatter and the provider model-config default. OpenAI only (an
    /// account of kind `openai`, `openai_codex` or `codex`); the org/project
    /// must already be approved for the program.
    #[arg(long, value_name = "PROGRAM", value_parser = parse_cyber)]
    pub cyber: Option<rupu_providers::types::CyberAccessProgram>,
    /// Engagement profile(s) for this run — the asset domain(s) findings are
    /// validated against (e.g. `network`, `binary`, or a composite like
    /// `pentest`). Repeatable or comma-separated. Empty = the `code` path.
    #[arg(
        long = "engagement-profile",
        visible_alias = "engagement-profiles",
        value_name = "ID",
        value_delimiter = ','
    )]
    pub engagement_profiles: Vec<String>,
    /// A skill this run may load, on top of the agent's own; repeat the flag
    /// for several. A coordinator passes a workflow step's `skills:` this
    /// way. `--continue` keeps the continued run's unless this is given,
    /// which replaces the whole list.
    #[arg(long = "skill", value_name = "SKILL")]
    pub skills: Vec<String>,
    /// A skill whose body goes in this run's system prompt; repeat the flag
    /// for several.
    #[arg(long = "preload-skill", value_name = "SKILL")]
    pub preload_skills: Vec<String>,
    /// The manifest (JSON) of skills shipped to this host for the run; they
    /// stand in for installed skills of the same layer and name. A
    /// coordinator's placed-unit launch passes it.
    #[arg(long = "skill-bundle", hide = true, value_name = "JSON")]
    pub skill_bundle: Option<String>,
    /// Turn this run's messaging tools off, and its children's, as an
    /// agent's `messaging: false` would. A placed unit's coordinator passes
    /// it for a workflow whose messaging is off.
    #[arg(long)]
    pub no_messaging: bool,
    /// A messaging tool this run is offered, and only these; repeat the
    /// flag for several (`--messaging-tool=` alone for none), as a
    /// workflow's `messaging: { tools }` gives its steps. A placed unit's
    /// coordinator passes them. Only `board.*` / `msg.*` tools.
    #[arg(
        long = "messaging-tool",
        value_name = "NAME",
        value_parser = parse_messaging_tool,
        conflicts_with = "no_messaging"
    )]
    pub messaging_tools: Vec<String>,
    /// Continue an earlier run of this agent from its transcript instead
    /// of starting fresh: the earlier conversation is rebuilt. Every flag and
    /// the target the original run was launched with are restored (recorded
    /// as `RunStart.launch_args`); a flag given here replaces only its own
    /// setting. A repo target reuses the checkout the original run cloned.
    /// Run it from the same directory as the original run.
    ///
    /// With no prompt, an interrupted run is told it was interrupted and
    /// carries on; a run that had already finished prints its recorded
    /// answer without calling the model; and a run that failed on a
    /// provider-side outcome (a refusal, say) is continued only with
    /// `--model` or `--provider`, on that model.
    ///
    /// With a prompt (positional, when it is not a run target, or
    /// `--prompt`), any ended run continues: an interrupted one gets the
    /// interruption note and then the prompt, a finished one gets the prompt
    /// as a new turn, and a failed one continues on the same model too. The
    /// prompt is never restored from, or recorded in, the launch command: it
    /// is in the new run's conversation, which a `--continue` of that run
    /// rebuilds.
    #[arg(long = "continue", value_name = "AGENT_RUN_ID")]
    pub continue_from: Option<String>,
    /// Internal one-shot replacement intent. Never recorded as a continuing action.
    #[arg(long, hide = true, requires = "continue_from", conflicts_with_all = ["skills", "preload_skills", "engagement_profiles", "launch_lists"], value_parser = rupu_runtime::continuation_options::ContinuationListOverrides::decode)]
    pub continue_options: Option<rupu_runtime::continuation_options::ContinuationListOverrides>,
    /// Normalized resolved launch lists, recorded to preserve explicit empty selections.
    #[arg(long, hide = true, value_parser = rupu_runtime::continuation_options::ContinuationListOverrides::decode)]
    pub launch_lists: Option<rupu_runtime::continuation_options::ContinuationListOverrides>,
    /// Model for this run, overriding the agent's `model:` and the config
    /// default.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Provider for this run, overriding the agent's `provider:` and the
    /// config default.
    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,
    /// Set when another run launched this one (`--launch-*`, hidden).
    #[command(flatten)]
    pub launch: crate::cmd::launch_link::LaunchLinkArgs,
    /// The arguments this invocation named on its command line, which a
    /// `--continue` keeps over the ones it restores. Filled by
    /// [`parse_launch_args`]; an `Args` built in code names none.
    #[arg(skip)]
    pub explicit: Explicit,
}

/// The clap ids of the arguments a `rupu run` command line named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Explicit(std::collections::BTreeSet<String>);

impl Explicit {
    fn of(matches: &clap::ArgMatches) -> Self {
        Self(
            matches
                .ids()
                .filter(|id| {
                    matches!(
                        matches.value_source(id.as_str()),
                        Some(clap::parser::ValueSource::CommandLine)
                    )
                })
                .map(|id| id.as_str().to_string())
                .collect(),
        )
    }

    fn has(&self, id: &str) -> bool {
        self.0.contains(id)
    }
}

/// The `rupu run` arguments that reproduce `args` (the tokens after `run`),
/// recorded as `RunStart.launch_args` for `--continue` to restore: `run_id`
/// is the run's own, and the prompt, `--continue` and a `target` that is not
/// a run target (the prompt's leading words) are left out.
///
/// It names every field of [`Args`] with no `..`, as [`restore_launch`]
/// does, so a new flag fails to compile until it is rendered here too.
fn launch_argv(args: &Args, run_id: &str) -> Vec<String> {
    use clap::ValueEnum;
    let Args {
        agent,
        exact_agent_definition,
        target,
        prompt: _,
        prompt_flag: _,
        mode,
        no_stream,
        view,
        into,
        tmp,
        run_id: _,
        codename,
        message_space,
        participant,
        findings_profile,
        cyber,
        engagement_profiles,
        skills,
        preload_skills,
        skill_bundle,
        no_messaging,
        messaging_tools,
        continue_from: _,
        continue_options: _,
        launch_lists,
        model,
        provider,
        launch:
            crate::cmd::launch_link::LaunchLinkArgs {
                launch_depth,
                launch_ceiling,
                parent_run,
                root_run,
                usage_root,
                launch_agents,
                launch_workflows,
                launch_actions,
                launch_no_messaging,
                launch_strict_approval,
            },
        explicit: _,
    } = args;
    let path = |p: &std::path::PathBuf| p.display().to_string();
    let names = |n: &crate::cmd::launch_link::Names| n.0.join(",");
    let mut out = vec![agent.clone()];
    out.extend(
        target
            .iter()
            .filter(|t| crate::run_target::parse_run_target(t).is_ok())
            .cloned(),
    );
    let values = [
        ("run-id", Some(run_id.to_string())),
        ("exact-agent-definition", exact_agent_definition.clone()),
        ("mode", mode.clone()),
        (
            "view",
            view.and_then(|v| v.to_possible_value())
                .map(|v| v.get_name().to_string()),
        ),
        ("into", into.as_ref().map(path)),
        ("codename", codename.as_ref().map(ToString::to_string)),
        ("message-space", message_space.as_ref().map(path)),
        ("participant", participant.clone()),
        ("findings-profile", findings_profile.map(|p| p.to_string())),
        ("cyber", cyber.map(|c| c.as_wire().to_string())),
        ("skill-bundle", skill_bundle.clone()),
        (
            "launch-lists",
            launch_lists
                .as_ref()
                .map(|v| serde_json::to_string(v).expect("string-list serialization")),
        ),
        ("model", model.clone()),
        ("provider", provider.clone()),
        ("launch-depth", launch_depth.map(|d| d.to_string())),
        (
            "launch-ceiling",
            launch_ceiling.map(|m| m.as_str().to_string()),
        ),
        ("parent-run", parent_run.clone()),
        ("root-run", root_run.clone()),
        ("usage-root", usage_root.as_ref().map(path)),
        ("launch-agents", launch_agents.as_ref().map(names)),
        ("launch-workflows", launch_workflows.as_ref().map(names)),
        ("launch-actions", launch_actions.as_ref().map(names)),
    ];
    let lists = [
        ("engagement-profile", engagement_profiles),
        ("skill", skills),
        ("preload-skill", preload_skills),
        ("messaging-tool", messaging_tools),
    ];
    for (flag, v) in values {
        out.extend(v.map(|v| format!("--{flag}={v}")));
    }
    for (flag, list) in lists {
        out.extend(list.iter().map(|v| format!("--{flag}={v}")));
    }
    for (flag, on) in [
        ("no-stream", no_stream),
        ("tmp", tmp),
        ("no-messaging", no_messaging),
        ("launch-no-messaging", launch_no_messaging),
        ("launch-strict-approval", launch_strict_approval),
    ] {
        if *on {
            out.push(format!("--{flag}"));
        }
    }
    out
}

/// A `--continue` invocation (`now`) over the command the continued run
/// recorded: each setting comes from `now` when its command line named it,
/// else from `recorded`. The run id, `--continue` and the prompt are always
/// `now`'s: [`launch_argv`] records no prompt, so `recorded` has none, and
/// the earlier prompts are in the rebuilt conversation. `now`'s positional
/// prompt words are moved out of `target` first ([`Args::prompt_words_out_of_target`]),
/// so a prompt never displaces the recorded run target. A setting spelled by
/// several flags takes them all from one side: the clone destination
/// (`--into` / `--tmp`), the message space (`--message-space` /
/// `--participant`), the messaging (`--no-messaging` /
/// `--messaging-tool`) and the launch link (`--launch-*`).
///
/// It names every field of [`Args`] with no `..`, as [`launch_argv`] does,
/// so a new flag fails to compile until its merge is decided here.
fn restore_launch(mut recorded: Args, mut now: Args) -> Args {
    hydrate_launch_lists(&mut recorded);
    hydrate_launch_lists(&mut now);
    fn pick<T>(given: bool, now: T, recorded: T) -> T {
        if given {
            now
        } else {
            recorded
        }
    }
    let Args {
        agent,
        exact_agent_definition,
        target,
        prompt,
        prompt_flag,
        mode,
        no_stream,
        view,
        into,
        tmp,
        run_id,
        codename,
        message_space,
        participant,
        findings_profile,
        cyber,
        engagement_profiles,
        skills,
        preload_skills,
        skill_bundle,
        no_messaging,
        messaging_tools,
        continue_from,
        continue_options,
        launch_lists,
        model,
        provider,
        launch,
        explicit,
    } = now;
    let given = |id: &str| explicit.has(id);
    let skills_given = given("skills") || launch_lists.as_ref().is_some_and(|v| v.skills.is_some());
    let preload_given = given("preload_skills")
        || launch_lists
            .as_ref()
            .is_some_and(|v| v.preload_skills.is_some());
    let profiles_given = given("engagement_profiles")
        || launch_lists
            .as_ref()
            .is_some_and(|v| v.engagement_profiles.is_some());
    let dest = given("into") || given("tmp");
    let space = given("message_space") || given("participant");
    let messaging = given("no_messaging") || given("messaging_tools");
    let linked = [
        "launch_depth",
        "launch_ceiling",
        "parent_run",
        "root_run",
        "usage_root",
        "launch_agents",
        "launch_workflows",
        "launch_actions",
        "launch_no_messaging",
        "launch_strict_approval",
    ]
    .into_iter()
    .any(given);
    Args {
        agent,
        exact_agent_definition: pick(
            given("exact_agent_definition"),
            exact_agent_definition,
            recorded.exact_agent_definition,
        ),
        target: pick(given("target"), target, recorded.target),
        prompt,
        prompt_flag,
        mode: pick(given("mode"), mode, recorded.mode),
        no_stream: pick(given("no_stream"), no_stream, recorded.no_stream),
        view: pick(given("view"), view, recorded.view),
        into: pick(dest, into, recorded.into),
        tmp: pick(dest, tmp, recorded.tmp),
        run_id,
        codename: pick(given("codename"), codename, recorded.codename),
        message_space: pick(space, message_space, recorded.message_space),
        participant: pick(space, participant, recorded.participant),
        findings_profile: pick(
            given("findings_profile"),
            findings_profile,
            recorded.findings_profile,
        ),
        cyber: pick(given("cyber"), cyber, recorded.cyber),
        engagement_profiles: pick(
            profiles_given,
            engagement_profiles,
            recorded.engagement_profiles,
        ),
        skills: pick(skills_given, skills, recorded.skills),
        preload_skills: pick(preload_given, preload_skills, recorded.preload_skills),
        skill_bundle: pick(given("skill_bundle"), skill_bundle, recorded.skill_bundle),
        no_messaging: pick(messaging, no_messaging, recorded.no_messaging),
        messaging_tools: pick(messaging, messaging_tools, recorded.messaging_tools),
        continue_from,
        continue_options,
        launch_lists: pick(given("launch_lists"), launch_lists, recorded.launch_lists),
        model: pick(given("model"), model, recorded.model),
        provider: pick(given("provider"), provider, recorded.provider),
        launch: pick(linked, launch, recorded.launch),
        explicit,
    }
}

/// The normalized record is not an override of new explicit command flags.
fn hydrate_launch_lists(args: &mut Args) {
    if let Some(saved) = &args.launch_lists {
        if !args.explicit.has("skills") {
            if let Some(v) = &saved.skills {
                args.skills = v.clone();
            }
        }
        if !args.explicit.has("preload_skills") {
            if let Some(v) = &saved.preload_skills {
                args.preload_skills = v.clone();
            }
        }
        if !args.explicit.has("engagement_profiles") {
            if let Some(v) = &saved.engagement_profiles {
                args.engagement_profiles = v.clone();
            }
        }
    }
}

/// Called after both recorded-command restore and pre-command skill carrying.
/// All three selected lists are recorded, including empty values. No agent or
/// shipped-bundle declarations are changed by this launch-level selection.
fn resolve_continuation_lists(args: &mut Args) -> anyhow::Result<()> {
    let changed = args.continue_options.is_some();
    if let Some(options) = args.continue_options.take() {
        options.validate().map_err(anyhow::Error::msg)?;
        options.apply(
            &mut args.skills,
            &mut args.preload_skills,
            &mut args.engagement_profiles,
        );
    }
    if changed || args.launch_lists.is_some() {
        let resolved = rupu_runtime::continuation_options::ContinuationListOverrides::resolved(
            args.skills.clone(),
            args.preload_skills.clone(),
            args.engagement_profiles.clone(),
        );
        resolved.validate().map_err(anyhow::Error::msg)?;
        args.launch_lists = Some(resolved);
    }
    Ok(())
}

fn parse_findings_profile(s: &str) -> Result<rupu_coverage::FindingProfile, String> {
    s.parse()
}

fn parse_cyber(s: &str) -> Result<rupu_providers::types::CyberAccessProgram, String> {
    s.parse()
}

/// `--messaging-tool`: a tool that needs the message bus, canonical or
/// alias; empty stands for none.
fn parse_messaging_tool(s: &str) -> Result<String, String> {
    if !s.is_empty() {
        rupu_tools::ToolCatalog::builtin()
            .resolve_messaging(&[s.to_string()])
            .map_err(|e| e.to_string())?;
    }
    Ok(s.to_string())
}

impl Args {
    /// A positional `target` that is not a run target is the prompt's
    /// leading words (the rule `run_inner` applies when it builds the user
    /// message): move them into the prompt, ahead of `--prompt` when given
    /// (else of the positional prompt), and stop counting `target` as named.
    /// A `--continue` does this before it restores the recorded command, so
    /// `rupu run a --continue <id> "go on"` keeps the original run target.
    fn prompt_words_out_of_target(mut self) -> Self {
        let Some(words) = self
            .target
            .take_if(|t| crate::run_target::parse_run_target(t).is_err())
        else {
            return self;
        };
        let join = |rest: Option<String>| match rest {
            Some(rest) => format!("{words} {rest}"),
            None => words.clone(),
        };
        if self.prompt_flag.is_some() {
            self.prompt_flag = Some(join(self.prompt_flag.take()));
        } else {
            self.prompt = Some(join(self.prompt.take()));
        }
        self.explicit.0.remove("target");
        self
    }

    /// The prompt this command gives, when it gives a non-blank one: `--prompt`
    /// over the positional prompt (after [`Self::prompt_words_out_of_target`]).
    fn given_prompt(&self) -> Option<&str> {
        self.prompt_flag
            .as_deref()
            .or(self.prompt.as_deref())
            .filter(|p| !p.trim().is_empty())
    }

    /// The launch's messaging, from `--no-messaging` / `--messaging-tool`.
    pub fn messaging(&self) -> rupu_runtime::argv::LaunchMessaging {
        use rupu_runtime::argv::LaunchMessaging;
        if self.no_messaging {
            LaunchMessaging::Off
        } else if self.messaging_tools.is_empty() {
            LaunchMessaging::Default
        } else {
            LaunchMessaging::Tools(
                self.messaging_tools
                    .iter()
                    .filter(|t| !t.is_empty())
                    .cloned()
                    .collect(),
            )
        }
    }
}

/// `--codename`: a codename with at least one segment. A malformed one is a
/// usage error, never silently replaced by a derived name.
pub(crate) fn parse_codename(s: &str) -> Result<rupu_codename::Codename, String> {
    s.parse::<rupu_codename::Codename>()
        .map_err(|e| e.to_string())
        .and_then(|c| {
            if c.segments.is_empty() {
                Err(format!("`{s}` is not a codename"))
            } else {
                Ok(c)
            }
        })
}

/// `--message-space` and `--participant` come as a pair. clap already
/// refuses one without the other at parse time; this keeps `run_inner` honest
/// for an `Args` built by hand.
fn space_pair(args: &Args) -> anyhow::Result<Option<(&Path, &str)>> {
    match (args.message_space.as_deref(), args.participant.as_deref()) {
        (Some(dir), Some(participant)) => Ok(Some((dir, participant))),
        (None, None) => Ok(None),
        _ => anyhow::bail!("--message-space and --participant must be given together"),
    }
}

/// Whether a message space is an agentiflow's (its run dir) rather than
/// another run's `messages/` dir: a run joining it is the flow's pool unit.
fn is_flow_space(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| n != "messages")
}

/// `rupu run <agent> [target] [prompt] …` — OR `rupu run pause|resume
/// <run_id> …` — dispatched from a RAW-ARGV pre-pass, not a clap
/// `#[command(subcommand)]` enum.
///
/// ## Why not a clap subcommand (T7 regression, fixed here)
///
/// Task 7 originally modeled this as `Cmd::Run { action: RunCommand }`
/// where `RunCommand` was a `Subcommand` enum with named `Pause`/`Resume`
/// variants plus an `external_subcommand` catch-all (`Launch(Vec<String>)`)
/// for the agent-run case. That broke every FLAG-FIRST launcher
/// invocation — `rupu run --tmp github:owner/repo`, `rupu run --mode
/// bypass echo hi`, etc. — with `error: unexpected argument '--tmp'
/// found`.
///
/// Root cause: clap's derived subcommand dispatcher decides whether a
/// token is "a subcommand name" or "an option of the current command"
/// BEFORE the `external_subcommand` catch-all ever runs, and it makes
/// that call by looking at the token's syntax, not its position. A
/// leading `--flag` is always tried against the parent's own arg set
/// first; since the `Run` variant that held `action: RunCommand` had no
/// args of its own, `--tmp` had nothing to match and was rejected
/// outright. This reproduces identically even with `RunCommand` parsed
/// as its own top-level `Parser` (verified directly) — it isn't an
/// artifact of nesting under `Cmd::Run`, it's how clap resolves
/// subcommand-vs-option for any hyphen-leading token, full stop. No
/// arrangement of `Subcommand`/`external_subcommand` fixes this while
/// `pause`/`resume` remain real subcommand variants sharing the dispatch
/// point with the launcher.
///
/// ## The fix
///
/// `Cmd::Run` (see `lib.rs`) now captures its trailing tokens as a raw,
/// unparsed `Vec<String>` (`trailing_var_arg = true, allow_hyphen_values
/// = true` — verified this accepts a leading `--flag` fine, since it
/// isn't matched against any of the parent's own args). [`classify`]
/// then inspects those raw tokens *before* any clap re-parse: if the
/// first token is exactly `pause` or `resume`, it's the corresponding
/// control action; otherwise it's the launcher, re-parsed into [`Args`]
/// by [`parse_launch_args`] with byte-for-byte pre-Task-7 semantics
/// (agent-first AND flag-first).
///
/// Reserved-name caveat (mirrors `cargo`'s reserved subcommand names):
/// an agent literally named `pause`, `resume`, or `list` cannot be launched
/// via `rupu run pause`/`rupu run resume`/`rupu run list` — those tokens
/// always resolve to the control actions below (`list` added alongside
/// [`RunAction::List`], the JSON run-listing surface rupu-cp's SSH host
/// connector shells out to).
#[derive(Debug, PartialEq, Eq)]
pub enum RunAction {
    /// Cooperatively pause a running workflow run at its next safe
    /// boundary. Delegates to the exact same primitive as
    /// `rupu workflow pause <run_id>` ([`crate::cmd::workflow::pause`]:
    /// `RunStore::pause` + the pause marker) — resume with
    /// `rupu run resume <run_id>` (or `rupu workflow resume`). A standalone
    /// agent run (`agent:<name>`) has no pause boundary and is refused with
    /// `PauseError::NotPausable`.
    Pause {
        /// Full run id (`run_<ULID>`) as printed by `rupu run` / `rupu
        /// workflow run`.
        run_id: String,
    },
    /// Resume a paused/failed run. Delegates to the exact same primitive
    /// as `rupu workflow resume <run_id>` ([`crate::cmd::workflow::resume_run`]):
    /// re-launches from the last checkpoint, skipping already-completed
    /// steps/units.
    Resume {
        /// Full run id (`run_<ULID>`) of the run to resume.
        run_id: String,
        /// Override permission mode for the resumed run
        /// (`ask` | `bypass` | `readonly`).
        mode: Option<String>,
        /// Use the plain line printer instead of the live graph view.
        plain: bool,
        /// Start every interrupted step and `for_each` unit over from its
        /// prompt instead of continuing it from its transcript.
        restart_interrupted: bool,
    },
    /// One-shot agent run: `rupu run <agent> [target] [prompt] …` (the
    /// default `rupu run` behavior — see [`Args`] for the full flag set).
    /// Carries the raw argv so the caller can re-parse it into [`Args`]
    /// via [`parse_launch_args`].
    Launch(Vec<String>),
    /// `rupu run list` — enumerate the run store as JSON.
    ///
    /// `list` is a reserved first token, like `pause` / `resume`: an agent
    /// literally named `list` is unreachable via `rupu run list`. This is the
    /// same accepted trade-off those two already carry.
    List {
        limit: usize,
        status: Option<String>,
    },
    /// `rupu run show <id>` — one run's detail, as rupu-cp's wire shape.
    ///
    /// `show` is a reserved first token, like `pause` / `resume` / `list`: an
    /// agent literally named `show` is unreachable via `rupu run show`.
    Show { run_id: String },
}

/// Wrapper so [`Args`] (a `clap::Args` flatten target, not itself a
/// `clap::Parser`) can be parsed standalone from the raw argv captured
/// by [`RunAction::Launch`].
#[derive(Parser, Debug)]
#[command(
    name = "rupu run",
    about = "Run one agent, optionally against a repo/PR/issue target"
)]
struct LaunchParser {
    #[command(flatten)]
    args: Args,
}

/// Re-parse the argv captured by [`RunAction::Launch`] into [`Args`] —
/// identical positional/flag semantics to the pre-Task-7 `rupu run
/// <agent> …` parse (agent-first AND flag-first both work, since `Args`
/// is plain `clap::Args`, not a subcommand).
pub fn parse_launch_args(argv: Vec<String>) -> Result<Args, clap::Error> {
    use clap::{CommandFactory, FromArgMatches};
    let matches = LaunchParser::command()
        .try_get_matches_from(std::iter::once("rupu run".to_string()).chain(argv))?;
    let mut args = LaunchParser::from_arg_matches(&matches)?.args;
    args.explicit = Explicit::of(&matches);
    Ok(args)
}

/// Standalone parser for just the `resume` control action's flags,
/// re-parsed from the tail of the raw argv by [`classify`].
#[derive(Parser, Debug)]
#[command(name = "rupu run resume", about = "Resume a paused workflow run by id")]
struct ResumeArgsParser {
    /// Full run id (`run_<ULID>`) of the run to resume.
    run_id: String,
    /// Override permission mode for the resumed run
    /// (`ask` | `bypass` | `readonly`).
    #[arg(long)]
    mode: Option<String>,
    /// Use the plain line printer instead of the live graph view.
    #[arg(long)]
    plain: bool,
    /// Start every interrupted step and `for_each` unit over from its
    /// prompt instead of continuing it from its transcript.
    #[arg(long)]
    restart_interrupted: bool,
}

/// Classify the raw argv captured by `Cmd::Run` (everything after the
/// `run` token — see the module doc above for why this is a raw
/// pre-pass rather than a clap subcommand). Pure / no I/O, so it's
/// unit-testable exactly like the arg-parse tests were pre-fix.
pub fn classify(argv: Vec<String>) -> Result<RunAction, clap::Error> {
    match argv.first().map(String::as_str) {
        Some("pause") => {
            // Reuses `Args`-style clap parsing for just `<run_id>` so
            // arity/help/error messages stay consistent with the rest
            // of the CLI, without dragging `Args`'s much larger flag
            // set into the pause path.
            #[derive(Parser, Debug)]
            #[command(name = "rupu run pause", about = "Pause a running workflow run by id")]
            struct PauseArgsParser {
                /// Full run id (`run_<ULID>`) as printed by `rupu run` /
                /// `rupu workflow run`.
                run_id: String,
            }
            let parsed = PauseArgsParser::try_parse_from(
                std::iter::once("rupu run pause".to_string()).chain(argv.into_iter().skip(1)),
            )?;
            Ok(RunAction::Pause {
                run_id: parsed.run_id,
            })
        }
        Some("resume") => {
            let parsed = ResumeArgsParser::try_parse_from(
                std::iter::once("rupu run resume".to_string()).chain(argv.into_iter().skip(1)),
            )?;
            Ok(RunAction::Resume {
                run_id: parsed.run_id,
                mode: parsed.mode,
                plain: parsed.plain,
                restart_interrupted: parsed.restart_interrupted,
            })
        }
        Some("list") => {
            #[derive(Parser, Debug)]
            #[command(
                name = "rupu run list",
                about = "List recent workflow runs, newest first"
            )]
            struct ListArgsParser {
                /// Return at most N runs, newest first.
                #[arg(long, default_value_t = 10_000)]
                limit: usize,
                /// Filter by status (`running`, `completed`, `failed`, …).
                #[arg(long)]
                status: Option<String>,
            }
            let parsed = ListArgsParser::try_parse_from(
                std::iter::once("rupu run list".to_string()).chain(argv.into_iter().skip(1)),
            )?;
            Ok(RunAction::List {
                limit: parsed.limit,
                status: parsed.status,
            })
        }
        Some("show") => {
            #[derive(Parser, Debug)]
            #[command(name = "rupu run show", about = "Show one workflow run's detail")]
            struct ShowArgsParser {
                /// Full run id (`run_<ULID>`).
                run_id: String,
            }
            let parsed = ShowArgsParser::try_parse_from(
                std::iter::once("rupu run show".to_string()).chain(argv.into_iter().skip(1)),
            )?;
            Ok(RunAction::Show {
                run_id: parsed.run_id,
            })
        }
        _ => Ok(RunAction::Launch(argv)),
    }
}

pub async fn handle(
    argv: Vec<String>,
    global_format: Option<crate::output::formats::OutputFormat>,
) -> ExitCode {
    match classify(argv) {
        Ok(RunAction::Launch(argv)) => match parse_launch_args(argv) {
            Ok(args) => match run_inner(args).await {
                Ok(()) => ExitCode::from(0),
                Err(e) => crate::output::diag::fail(e),
            },
            Err(e) => e.exit(),
        },
        Ok(RunAction::Pause { run_id }) => match crate::cmd::workflow::pause(&run_id).await {
            Ok(()) => ExitCode::from(0),
            Err(e) => crate::output::diag::fail(e),
        },
        Ok(RunAction::Resume {
            run_id,
            mode,
            plain,
            restart_interrupted,
        }) => {
            match crate::cmd::workflow::resume_run(
                &run_id,
                mode.as_deref(),
                plain,
                false,
                restart_interrupted,
            )
            .await
            {
                Ok(()) => ExitCode::from(0),
                Err(e) => crate::output::diag::fail(e),
            }
        }
        Ok(RunAction::List { limit, status }) => match list(limit, status, global_format).await {
            Ok(()) => ExitCode::from(0),
            Err(e) => crate::output::diag::fail(e),
        },
        Ok(RunAction::Show { run_id }) => match show(run_id, global_format).await {
            Ok(()) => ExitCode::from(0),
            Err(e) => crate::output::diag::fail(e),
        },
        Err(e) => e.exit(),
    }
}

/// `rupu run list` — enumerate the run store.
///
/// Sorts **before** truncating. (`rupu workflow runs` does the reverse —
/// `.take(limit)` on unsorted `store.list()` output — so a small `--limit`
/// there returns an arbitrary subset rather than the newest N. Do not
/// replicate that.)
///
/// Emits `rupu_cp::api::runs::RunListRow` verbatim (via
/// [`rupu_cp::api::runs::RunListRow::with_usage`]) — do NOT hand-roll a
/// parallel row shape here. A previous version of this command had its own
/// `RunListJsonRow` that omitted `usage` / `turns` / `duration_ms`; the SSH
/// host connector shells this command and returns its rows unmodified, and
/// the web UI reads `usage.input_tokens` unguarded, so the omission crashed
/// the whole runs list for any remote SSH host. See
/// `crates/rupu-cp/src/api/runs.rs`'s doc comment on `RunListRow`.
///
/// Deliberately does NOT delegate its filter/sort/truncate/build sequence to
/// `rupu_cp::api::runs::query_run_rows` even though `query_run_rows` is now
/// `pub` and does the same four steps: the two functions' status filters are
/// different VOCABULARIES, not just different spellings of the same idea.
/// `--status` here does an EXACT `RunStatus::as_str()` match (any of the 8
/// values); `query_run_rows`'s `lifecycle` parameter is a 3-value GROUP
/// (`active` | `completed` | `failed`, see `rupu_cp::api::runs::in_lifecycle`).
/// Passing `--status` straight through as `lifecycle` would silently change
/// behavior rather than just move code: `--status failed` would start
/// matching `Rejected`/`Cancelled` runs too (folded into the `failed` group),
/// and `--status running`/`paused`/`pending`/`awaiting_approval` would stop
/// filtering at all, because `in_lifecycle`'s `_ => true` fallback treats any
/// unrecognized group name as "no filter". Forcing a shared call here would
/// require either narrowing `--status` to the 3 group names (a breaking CLI
/// change) or reimplementing the exact-match filter locally anyway — which is
/// exactly what this function already does. `RunListRow::with_usage` (the
/// part that genuinely IS shared) is reused; only the filter predicate is
/// not.
async fn list(
    limit: usize,
    status: Option<String>,
    global_format: Option<crate::output::formats::OutputFormat>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    // Resolve pricing exactly the way `show()` (below) does: global-only.
    // A MISSING config.toml is fine — `layer_files_locked` already treats
    // that as an empty layer and resolves `PricingConfig::default()` with
    // no error. A PRESENT but malformed one (ISSUES.md I-21) must fail the
    // command instead: these rows carry `usage`-derived cost figures a
    // user reads and trusts, so a config.toml typo must never silently
    // substitute default rates and print a wrong dollar amount as if it
    // were authoritative. (Contrast the `[ui]`-prefs fallback in
    // `cmd/workflow.rs` / `cmd/cron.rs`, which is fine to swallow — a
    // wrong pager/theme default has no correctness stakes.)
    let global_cfg_path = global.join("config.toml");
    let layers = rupu_config::LayerPaths::global_only(&global_cfg_path);
    let cfg = rupu_config::layer_files_locked(layers).map_err(|e| {
        tracing::warn!(
            path = %global_cfg_path.display(),
            error = %e,
            "config.toml failed to parse; refusing to compute run costs from default pricing"
        );
        anyhow::anyhow!(
            "failed to load {}: {e} (run cost figures cannot be trusted from a malformed config; fix or remove the file)",
            global_cfg_path.display()
        )
    })?;

    let mut all: Vec<_> = store
        .list()?
        .into_iter()
        .filter(|r| match &status {
            None => true,
            Some(s) => r.status.as_str() == s.as_str(),
        })
        .collect();

    all.sort_by_key(|r| std::cmp::Reverse(r.started_at));
    all.truncate(limit);

    // Each row carries its customer — recorded, else (a run that predates
    // customers) its workspace's current assignment — and is priced with
    // that customer's pricing (global + its layer), so a coordinator shelling
    // this command can filter by customer and sees the CP's figures. A
    // workspace whose assignment cannot be read does not fail the listing:
    // its rows omit the customer keys (one warning per workspace on stderr).
    let mut customers =
        rupu_cp::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(&global));
    let customer_pricing = rupu_cp::customers::CustomerPricing::new(global.clone(), cfg.pricing);
    let mut prices = rupu_cp::customers::PricingMemo::new(&customer_pricing);
    let mut rows: Vec<rupu_cp::api::runs::RunListRow> = all
        .iter()
        .map(|r| {
            rupu_cp::api::runs::RunListRow::for_listing(r, &store, &mut customers, &mut prices)
        })
        .collect();
    // An autoflow row's issue link and PR come from this host's claim store.
    let claims = rupu_cp::api::autoflow_claims::ClaimIndex::load(&global);
    for r in &mut rows {
        claims.apply(r);
    }

    let report = RunListReport {
        kind: "run_list",
        version: 1,
        summary: RunListSummary {
            count: rows.len(),
            limit,
            status_filter: status,
        },
        rows,
    };

    // `rupu run` has no table renderer for this view; JSON is the contract
    // consumed by rupu-cp's SshHostConnector::list_runs.
    match global_format.unwrap_or(crate::output::formats::OutputFormat::Table) {
        crate::output::formats::OutputFormat::Json => {
            println!("{}", serde_json::to_string(&report)?);
        }
        _ => {
            for row in &report.rows {
                println!(
                    "{}  {}  {}  {}",
                    row.id,
                    row.status.as_str(),
                    row.trigger,
                    row.started_at.to_rfc3339()
                );
            }
        }
    }
    Ok(())
}

/// `rupu run show <id>` — one run's detail, as rupu-cp's wire shape.
///
/// Resolves `PricingConfig` global-only (no project layering), mirroring
/// [`list`]'s global-only `RunStore` resolution. A MISSING `config.toml`
/// resolves to `PricingConfig::default()` with no error — that's the
/// expected fresh-install case. A PRESENT but malformed one FAILS the
/// command (ISSUES.md I-21): this run's cost figures are numbers a user
/// reads and trusts, so a config.toml typo must never silently substitute
/// default rates and print a wrong dollar amount as if it were
/// authoritative.
async fn show(
    run_id: String,
    global_format: Option<crate::output::formats::OutputFormat>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    // Resolve a fragment (compact form / bare suffix / unambiguous prefix)
    // through the SAME resolver `rupu workflow show-run` uses
    // (`cmd::workflow::resolve_run_fragment`), so both commands accept
    // identical identifiers instead of `run show` requiring an exact id
    // while `workflow show-run` accepts a 6-char suffix. Resolved once,
    // right here, then the full id flows downstream.
    let run_id = crate::cmd::workflow::resolve_run_fragment(&store, &run_id)?;
    let global_cfg_path = global.join("config.toml");
    let layers = rupu_config::LayerPaths::global_only(&global_cfg_path);
    let cfg = rupu_config::layer_files_locked(layers).map_err(|e| {
        tracing::warn!(
            path = %global_cfg_path.display(),
            error = %e,
            "config.toml failed to parse; refusing to compute run cost from default pricing"
        );
        anyhow::anyhow!(
            "failed to load {}: {e} (run cost figures cannot be trusted from a malformed config; fix or remove the file)",
            global_cfg_path.display()
        )
    })?;

    // Emit rupu-cp's own detail payload verbatim — do NOT re-shape it here.
    // See `query_run_detail`'s doc comment (crates/rupu-cp/src/api/runs.rs)
    // for why: the SSH `get_run` path shells this exact command and returns
    // the result, so byte-identical output here is what keeps the remote
    // path in sync with the local `mirror_get_run` path (both call
    // `query_run_detail`).
    // Priced at the run's attributed customer, exactly as `run list` (and
    // the CP's own detail) prices it.
    let mut customers =
        rupu_cp::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(&global));
    let customer_pricing = rupu_cp::customers::CustomerPricing::new(global.clone(), cfg.pricing);
    let mut prices = rupu_cp::customers::PricingMemo::new(&customer_pricing);
    let item =
        rupu_cp::api::runs::query_run_detail(&store, &run_id, &mut prices, Some(&mut customers))
            .map_err(|e| anyhow::anyhow!("run {run_id}: {e}"))?;

    match global_format.unwrap_or(crate::output::formats::OutputFormat::Table) {
        crate::output::formats::OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "kind": "run_show",
                    "version": 1,
                    "item": item,
                }))?
            );
        }
        _ => println!("{}", serde_json::to_string_pretty(&item)?),
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct RunListSummary {
    count: usize,
    limit: usize,
    status_filter: Option<String>,
}

/// Contract note: `rows` is `rupu_cp::api::runs::RunListRow`, whose
/// `started_at` / `finished_at` serialize via serde (RFC-3339 with a `Z`
/// suffix), NOT `.to_rfc3339()` (which emits `+00:00`). rupu-cp's fan-out
/// merge sorts these fields with a LEXICOGRAPHIC string compare
/// (`sort_values_newest_first`), and `'+'` (0x2B) sorts before `'Z'` (0x5A) —
/// so a `.to_rfc3339()` row would silently sort as older than it is. Do not
/// "tidy" this into a hand-formatted string; `rupu workflow runs` does that
/// (`%Y-%m-%d %H:%M:%S`) and its rows consequently cannot be merge-sorted
/// against local ones.
#[derive(serde::Serialize)]
struct RunListReport {
    kind: &'static str,
    version: u8,
    rows: Vec<rupu_cp::api::runs::RunListRow>,
    summary: RunListSummary,
}

/// Pin a registered execution root for exact launches. Legacy launches retain
/// ancestor discovery; an absent own .rupu does not require an exact launch to
/// inherit another project's configuration, skills or artifact directories.
fn launch_project_root(
    global: &Path,
    pwd: &Path,
    proof: Option<&str>,
) -> anyhow::Result<Option<PathBuf>> {
    if let Some(raw) = proof {
        #[cfg(unix)]
        {
            let binding = rupu_runtime::exact_agent::Binding::decode(raw)?;
            rupu_runtime::exact_agent::load(global, &binding, pwd)?;
            return Ok(Some(PathBuf::from(binding.project_path)));
        }
        #[cfg(not(unix))]
        {
            let _ = (global, raw);
            anyhow::bail!("exact global agent execution is unavailable on this platform");
        }
    }
    paths::project_root_for(pwd)
}

pub(crate) async fn run_inner(mut args: Args) -> anyhow::Result<()> {
    hydrate_launch_lists(&mut args);
    let global = paths::global_dir()?;
    paths::ensure_dir(&global)?;

    let pwd = std::env::current_dir()?;
    let project_root = launch_project_root(&global, &pwd, args.exact_agent_definition.as_deref())?;
    let transcripts = paths::transcripts_dir(&global, project_root.as_deref());

    // `--continue <agent_run_id>` restores the command the continued run was
    // launched with (its `RunStart.launch_args`), under the flags this one
    // names. A run recorded before the field, or a sub-agent's (which has no
    // command), restores nothing; its launch skills and skill bundle are
    // carried over instead.
    let prev_path = match args.continue_from.as_deref() {
        Some(prev) => Some(continued_transcript(&global, &transcripts, prev)?),
        None => None,
    };
    let recorded = match &prev_path {
        Some(path) => rupu_agent::continuation::launch_args(path)?,
        None => Vec::new(),
    };
    let restored = !recorded.is_empty();
    let args = if args.continue_from.is_some() {
        args.prompt_words_out_of_target()
    } else {
        args
    };
    let mut args = if restored {
        let prev = args.continue_from.clone().unwrap_or_default();
        let recorded = parse_launch_args(recorded)
            .map_err(|e| anyhow::anyhow!("run {prev}'s recorded command does not parse: {e}"))?;
        restore_launch(recorded, args)
    } else {
        args
    };
    // Restored exact launches also retain their explicit execution root. A
    // registered project without .rupu uses global defaults, not an ancestor layer.
    let project_root = if args.exact_agent_definition.is_some() {
        launch_project_root(&global, &pwd, args.exact_agent_definition.as_deref())?
    } else {
        project_root
    };
    let transcripts = paths::transcripts_dir(&global, project_root.as_deref());
    // The run the launch skills came from, so a failure to resolve them
    // says where they came from.
    let mut skills_carried_from: Option<String> = None;
    if let (Some(prev), Some(path)) = (args.continue_from.clone(), &prev_path) {
        let carried = if restored {
            (!args.explicit.has("skills") && !args.skills.is_empty())
                || (!args.explicit.has("preload_skills") && !args.preload_skills.is_empty())
        } else {
            carry_unrecorded(&global, &prev, path, &mut args)?
        };
        if carried {
            skills_carried_from = Some(prev);
        }
    }

    resolve_continuation_lists(&mut args)?;

    // Both-or-neither, refused before anything is touched.
    let space =
        space_pair(&args)?.map(|(dir, participant)| (dir.to_path_buf(), participant.to_string()));

    // Load the agent (project shadows global). `load_agent` takes the
    // parent of `agents/`, so pass `<global>` and `<project_root>`
    // (not `<project_root>/.rupu`) — but the project layout mounts
    // agents under `<project_root>/.rupu/agents/`, so the parent is
    // `<project_root>/.rupu`.
    let project_agents_parent = project_root.as_ref().map(|p| p.join(".rupu"));
    //
    // The shipped skills (`--skill-bundle`) overlay the installed ones, so
    // they are known before the agent's `skills:` are checked.
    let skill_bundle = args
        .skill_bundle
        .as_deref()
        .map(|json| parse_skill_bundle(json, "--skill-bundle"))
        .transpose()?;
    let skill_overlay = match &skill_bundle {
        Some(m) => rupu_skills::ship::overlay_for(&rupu_skills::ship::cache_dir(&global), m)?,
        None => Vec::new(),
    };
    #[cfg(not(unix))]
    anyhow::ensure!(
        args.exact_agent_definition.is_none(),
        "exact global agent execution is unavailable on this platform"
    );
    #[cfg(unix)]
    let exact = args.exact_agent_definition.as_deref().map(|raw| -> anyhow::Result<_> {
        anyhow::ensure!(args.target.is_none() && args.into.is_none() && !args.tmp && space.is_none() && args.launch.link().is_none(), "exact global execution cannot change its reviewed project or inherit a process launch link");
        let binding = rupu_runtime::exact_agent::Binding::decode(raw)?;
        anyhow::ensure!(binding.effective_name == args.agent, "effective agent differs from exact definition binding");
        let loaded = rupu_runtime::exact_agent::load(&global, &binding, &pwd)?;
        anyhow::ensure!(project_root.as_deref() == Some(Path::new(&binding.project_path)), "execution project discovery differs from reviewed root");
        Ok(loaded)
    }).transpose()?;
    let load_default = || {
        load_agent_in(
            &global,
            project_agents_parent.as_deref(),
            &args.agent,
            &skill_overlay,
        )
    };
    #[cfg(unix)]
    let spec = if let Some(loaded) = &exact {
        rupu_agent::loader::validate_loaded_agent_in(
            &loaded.spec,
            &global,
            project_agents_parent.as_deref(),
            &skill_overlay,
        )?;
        loaded.spec.clone()
    } else {
        load_default()?
    };
    #[cfg(not(unix))]
    let spec = load_default()?;

    // Resolve config (global + customer + project).
    let cfg_paths = paths::config_paths(&global, project_root.as_deref(), &pwd)?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    let prefs = UiPrefs::resolve(&cfg.ui, false, None, None, args.view);

    // Resolve permission mode.
    let parse = |s: &str| PermissionMode::parse(s).ok();
    let cli_mode = args.mode.as_deref().and_then(parse);
    let agent_mode = spec.permission_mode.as_deref().and_then(parse);
    // Project-level mode override is rare; v0 reads only the cli/agent/global path.
    let project_mode = None;
    let global_mode = cfg.permission_mode.as_deref().and_then(parse);
    let mode = resolve_mode(cli_mode, agent_mode, project_mode, global_mode);

    // Non-TTY + Ask = abort (spec rule) — except a run another run launched
    // (W7): nobody is at its terminal, so `ask` runs unattended, as a
    // workflow step's does (allowed, with a `permission_mode_degraded`
    // notice).
    let launched = args.launch.link().is_some();
    if matches!(mode, PermissionMode::Ask) && !launched && !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "non-tty + ask mode: rerun with `--mode bypass` or `--mode readonly`, \
             or run from an interactive terminal"
        );
    }

    // Workspace upsert.
    let ws_store = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    };
    #[cfg(unix)]
    let ws = if let Some(loaded) = &exact {
        // Use the exact selected registration, never path-deduplicating upsert.
        let ws: rupu_workspace::Workspace = toml::from_str(&loaded.registration_raw)?;
        anyhow::ensure!(
            ws.id == loaded.review.binding.workspace_id
                && ws.path == loaded.review.binding.project_path,
            "execution registration mismatch"
        );
        rupu_runtime::exact_agent::load(&global, &loaded.review.binding, &pwd)?;
        ws
    } else {
        rupu_workspace::upsert(&ws_store, &pwd)?
    };
    #[cfg(not(unix))]
    let ws = rupu_workspace::upsert(&ws_store, &pwd)?;
    if let Err(err) = crate::cmd::repos::auto_track_checkout(&global, &pwd) {
        warn!(path = %pwd.display(), error = %err, "failed to auto-track checkout");
    }

    // Transcript path. Computed here — earlier than it logically "belongs"
    // relative to the provider build below — because the netflow sink
    // installed right after it needs a concrete path to stream into, and
    // that install must land before `build_for_provider_with_config` (a
    // few lines down) constructs the provider client. See the netflow
    // comment below for why the ordering is load-bearing.
    let run_id = args
        .run_id
        .clone()
        .unwrap_or_else(|| format!("run_{}", Ulid::new()));
    let codename = match args.codename.clone() {
        Some(codename) => codename,
        None => standalone_codename(
            &run_id,
            &spec.name,
            placed_codename_override(
                args.run_id.is_some(),
                std::env::var(rupu_runtime::argv::CODENAME_ENV).ok(),
            ),
        ),
    };
    paths::ensure_dir(&transcripts)?;
    let transcript_path = transcripts.join(format!("{run_id}.jsonl"));
    let mut launch_args = launch_argv(&args, &run_id);

    // Every `rupu run` streams its coverage to a run-scoped file so a
    // coordinator can collect a placed unit's findings (spec
    // 2026-09-30-rupu-remote-findings-transport-design.md §A1).
    let coverage_stream = rupu_coverage::stream_path(&global.join("runs"), &run_id);

    // `--continue <agent_run_id>`: rebuild the interrupted run's conversation
    // from its transcript (recover-on-interrupt spec §1). Same transcripts
    // dir as the new run, so run it from the same project.
    //
    // With `--model`/`--provider` on this command line, a run that failed on
    // an outcome is continued too (`prepare_recovery_continuation`); the
    // third element is that outcome, `None` for an interrupted run. With a
    // prompt, any ended run is continued (`prepare_prompted_continuation`).
    let prompted = args.continue_from.is_some() && args.given_prompt().is_some();
    let mut launch_skills = (args.skills.clone(), args.preload_skills.clone());
    let mut resume_from: Option<ResumeFrom> = match args.continue_from.as_deref().zip(prev_path) {
        None => None,
        Some((prev, prev_path)) => {
            use rupu_agent::continuation::{
                prepare_continuation, prepare_recovery_continuation, transcript_agent, Continuation,
            };
            // The runner truncates its transcript when it starts, so a
            // `--run-id` that already has one would wipe it — the run
            // being continued (which the continued run seeds from, and
            // whose `Seed` would then reference itself) or any other
            // run, such as an ancestor further up a continuation chain.
            if transcript_path.exists() {
                anyhow::bail!(
                    "--continue {prev} needs a new run id; --run-id {run_id} already has a transcript and the new run would overwrite it"
                );
            }
            let prev_agent = transcript_agent(&prev_path)?;
            if prev_agent != spec.name {
                anyhow::bail!("run {prev} was agent `{prev_agent}`, not `{}`", spec.name);
            }
            if prompted {
                let prepared = rupu_agent::continuation::prepare_prompted_continuation(&prev_path)?;
                Some(ResumeFrom::Prompted(prepared))
            } else {
                let prepared = if args.explicit.has("model") || args.explicit.has("provider") {
                    prepare_recovery_continuation(&prev_path)?
                } else {
                    prepare_continuation(&prev_path)?
                };
                match prepared {
                    Continuation::Finished { output } => {
                        // This run records nothing, but it is still a
                        // `rupu run`: start its streams so a coordinator reads
                        // "nothing recorded", not "host can't stream" (the
                        // netflow one only for a root — spec 2026-10-14 §N1).
                        start_coverage_stream(&coverage_stream, &run_id);
                        if args.run_id.is_some() && args.launch.link().is_none() {
                            crate::netflow_sink::start_root_stream(&global, &run_id);
                        }
                        println!("{output}");
                        eprintln!(
                            "run {prev} had already finished — printed its recorded answer without calling the model (give a prompt to carry the conversation on)"
                        );
                        return Ok(());
                    }
                    Continuation::Failed { error, seeded_from } => {
                        // A failed continuation's source run may still be
                        // continuable; name it so the user can.
                        let source = seeded_from
                            .as_deref()
                            .and_then(|p| p.file_stem())
                            .and_then(|s| s.to_str())
                            .map(|src| {
                                format!("; run {src}, which it continued, may still be continued with `--continue {src}`")
                            })
                            .unwrap_or_default();
                        anyhow::bail!(
                            "run {prev} ended in failure{} — that is not an interruption, so there is nothing to pick up; give it a prompt to carry on, or start a fresh run instead{source}",
                            error.map(|e| format!(" ({e})")).unwrap_or_default()
                        )
                    }
                    Continuation::Resume {
                        messages,
                        seed_source,
                        stopped_on,
                        loaded_skills,
                    } => Some(ResumeFrom::Noted {
                        messages,
                        seed_source,
                        stopped_on,
                        loaded_skills,
                    }),
                }
            }
        }
    };

    // The begin line goes first, even if the run records nothing: its
    // absence is how the coordinator tells "this host can't stream" from
    // "nothing recorded". Written after the `--continue` checks, which must
    // not touch a run's files before they pass.
    start_coverage_stream(&coverage_stream, &run_id);
    // The netflow stream follows the same rule, for a ROOT only: a run a
    // coordinator launched (`--run-id`) that no other run launched (no
    // `--launch-*` link). A launched child tees into its root's stream
    // instead, and a terminal `rupu run` tees nowhere (spec 2026-10-14
    // remote netflow transport §N1).
    let launch_link = args.launch.link();
    if args.run_id.is_some() && launch_link.is_none() {
        crate::netflow_sink::start_root_stream(&global, &run_id);
    }
    let netflow_stream = crate::netflow_sink::root_stream(&global, launch_link.as_ref(), &run_id);

    // Netflow capture. Two destinations: this run's own ledger FILE
    // (`<run_id>.jsonl`, rooted at the project when one already has a
    // `.rupu/netflow/` directory, global otherwise — see
    // `crate::netflow_sink::for_run` / `paths::netflow_dir`'s doc
    // comments; a ledger's lifecycle now matches this ONE run, it does
    // not persist traffic across other runs the way the pre-per-run-plan
    // shared ledger did) and this run's transcript (streams live).
    // `Origin::System` egress (auth/oauth, the update checker, ASN
    // refresh, CP fleet traffic) is NOT captured here or anywhere —
    // every production `Origin::System`/`Update`/`Cp` construction site
    // is wired to `Arc::new(NullSink)`; see
    // `crates/rupu-cp/web/src/components/netflow/ScopeDisclosure.tsx`
    // for the full accounting of what is and is not captured.
    //
    // MUST be built before `build_for_provider_with_config` below —
    // this run's provider client and SCM registry take the sink
    // explicitly at construction time, so building it after either of
    // those would leave this run's outbound HTTP unrecorded.
    //
    // `netflow_handle` is kept alive (not just the `Arc<dyn FlowSink>`
    // handed to the provider/registry below) so the tail of this
    // function can `shutdown()` it — see the comment down at
    // `body_result`'s `.await` for why that matters (Fix 2, Task 10
    // review round 2: nothing else in production ever calls
    // `shutdown()`, so the writer task's own periodic ticker is the
    // primary safety net, but a clean CLI exit should still flush
    // promptly rather than rely on that ticker's multi-second cadence).
    let netflow = crate::netflow_sink::for_run(
        &global,
        project_root.as_deref(),
        &run_id,
        &transcript_path,
        netflow_stream,
    );
    let netflow_sink = netflow.sink.clone();
    // Shared with the body so it can finish the capture before the run's
    // record turns terminal (below); whatever path skips that finishes it
    // after the body.
    let netflow = Arc::new(std::sync::Mutex::new(Some(netflow)));
    let netflow_for_body = Arc::clone(&netflow);

    // Everything below that can generate outbound HTTP (provider build,
    // SCM registry discovery, repo clone, the agent run itself) is wrapped
    // in this block so `netflow_handle.shutdown()` below runs whether the
    // run below succeeds OR fails (a failed run must still flush its
    // ledger — that's the whole reason invariant 2 exists). Plain `?`
    // inside would otherwise short-circuit straight out of `run_inner`
    // and skip the shutdown entirely.
    let body_result: anyhow::Result<()> = async move {
        // Credential resolver, shared by the SCM registry and the run's
        // assembler (and so its provider, its fallback hops and its
        // sub-agents).
        let resolver = Arc::new(crate::accounts::resolver_for(&cfg));

        // Build the SCM/issue registry from the same resolver + config the
        // LLM provider factory uses. Cheap when no platforms are configured;
        // missing credentials are skipped with INFO logs. `netflow_sink`
        // was built above, before this run's provider/registry — see the
        // comment there for why the ordering is load-bearing.
        let scm_registry = Arc::new(
            rupu_scm::Registry::discover(resolver.as_ref(), &cfg, netflow_sink.clone()).await,
        );

        // Process-wide subprocess-capture backend, warmed off the async
        // runtime (its first call blocks). Every run the assembler builds —
        // this one and its sub-agents — shares it.
        let net_capture = crate::netflow_sink::net_capture(&cfg.netflow).await;
        // The run is assembled from what this command says it wants (W3):
        // the agent, its origin, the overrides below. Provider, limits,
        // recovery, permission, grant, findings, netflow, `[bash]`, the usage
        // ledger and the frontmatter pins all come from the assembler.
        let assembler = rupu_runtime::assembly::RunAssembler::new(
            rupu_runtime::assembly::AssemblyContext {
                global: global.clone(),
                project_root: project_root.clone(),
                config: cfg.clone(),
                // The customer the config above was layered with.
                customer: cfg_paths.customer_slug.clone(),
                resolver: Arc::clone(&resolver),
                scm: Some(Arc::clone(&scm_registry)),
                // The engagement is resolved against the workspace, which a
                // target clone only creates below (`with_findings`).
                findings: crate::findings_opts::base_options(&global, &cfg.findings),
                net_capture: Some(net_capture),
                // The agents and workflows the run (and its sub-agents) can
                // read through the roster tools.
                catalog: Some(Arc::new(rupu_orchestrator::FsCatalog::for_project_root(
                    &global,
                    project_root.as_deref(),
                ))),
            },
        );

        // The --prompt flag takes precedence over the positional `prompt` argument.
        // This avoids the positional prompt being mis-parsed as a RunTarget when
        // the caller passes a prompt but no target (e.g. `rupu run agent "github:org/repo ..."`
        // would bind the string to `target` and attempt to parse it as a repo ref).
        let effective_prompt = args.prompt_flag.clone().or_else(|| args.prompt.clone());

        // Disambiguate: if `args.target` parses as a RunTarget, it's a target.
        // Otherwise treat it (plus the remainder) as part of the user prompt.
        let (run_target, user_message) = match args.target.as_deref() {
            None => (None, effective_prompt.unwrap_or_else(|| "go".into())),
            Some(s) => match crate::run_target::parse_run_target(s) {
                Ok(t) => (Some(t), effective_prompt.unwrap_or_else(|| "go".into())),
                Err(_) => {
                    // Not a target → it's the leading word(s) of the prompt.
                    let combined = match effective_prompt.as_deref() {
                        Some(p) => format!("{s} {p}"),
                        None => s.to_string(),
                    };
                    (None, combined)
                }
            },
        };

        // Leading `/skill` tokens invoke those skills (as a session turn
        // takes them): each joins the launch's skills, recorded as a
        // `--skill` so `--continue` keeps it, and its body goes ahead of the
        // rest of the prompt below. A refusal fails the run with the
        // launch's other skill failures.
        let skill_dirs =
            rupu_skills::LayerDirs::for_layers(&global, project_agents_parent.as_deref())
                .with_overlay(skill_overlay.clone());
        let (slash, slash_failure) =
            match rupu_runtime::assembly::resolve_slash_skills(&skill_dirs, &[], &user_message)
                .await
            {
                Ok(turn) => (turn, None),
                Err(e) => (
                    rupu_skills::SlashTurn {
                        invoked: Vec::new(),
                        prompt: user_message.clone(),
                    },
                    Some(e),
                ),
            };
        for f in &slash.invoked {
            let entry = format!("{}:{}", f.layer.as_str(), f.name);
            if !launch_skills.0.contains(&entry) {
                launch_args.extend(["--skill".to_string(), entry.clone()]);
                launch_skills.0.push(entry);
            }
        }

        // `--provider` / `--model` override the agent and the config. A
        // `## Run target` section joins the system prompt when a target is
        // set.
        let overrides = rupu_runtime::assembly::Overrides {
            provider: args.provider.clone(),
            model: args.model.clone(),
            system_prompt_suffix: run_target
                .as_ref()
                .map(crate::run_target::format_run_target_for_prompt),
            findings_profile: args.findings_profile,
            cyber: args.cyber,
            skills: launch_skills.0.clone(),
            preload_skills: launch_skills.1.clone(),
            launch_args,
            skill_overlay,
            messaging: args.messaging().resolve()?,
            ..Default::default()
        };

        // The provider is built before a target is cloned, so a typo'd
        // provider or a missing credential fails the command before anything
        // lands on disk — except a launch a coordinator named (`--run-id`):
        // nobody reads its terminal, so the failure is its run, recorded
        // below (transcript, metadata, run.json) under the id it was given.
        let (prepared, provider_failure) = match assembler
            .prepare_provider(&spec, &overrides, netflow_sink.clone())
            .await
        {
            Ok(prepared) => (Some(prepared), None),
            Err(e) if args.run_id.is_some() => (None, Some(e)),
            Err(e) => return Err(e.into()),
        };
        let (provider_name, model_name) = match &prepared {
            Some(p) => (p.provider_name.clone(), p.model.clone()),
            None => assembler.resolve_provider_model(&spec, &overrides),
        };
        // The skills are resolved before the clone too, but a skill that
        // doesn't resolve is a failed run, recorded below like any assembly
        // failure: it skips the clone instead of failing the command.
        let (resolved_skills, skills_failure) = match assembler
            .resolve_skills_for_launch(&spec, &overrides, &transcript_path)
            .await
        {
            Ok(skills) => (skills, slash_failure),
            Err(e) => (None, Some(e)),
        };

        // Construct ONE LineStreamPrinter for the whole run. Keeping a
        // single instance means a single MultiProgress + ticker — earlier
        // we built one for the header and another for the tail loop, and
        // their indicatif draw targets stomped on each other (visible as
        // two stale spinner rows under heavy tool-call traffic).
        let mut printer = crate::output::LineStreamPrinter::new();
        printer.agent_header(
            &spec.name,
            Some(&codename.to_string()),
            &provider_name,
            &model_name,
            &run_id,
        );

        // Clone the target repo for Repo/Pr targets. Three destination
        // modes, in priority order:
        //   1. `--tmp`           → tempfile::TempDir, auto-deleted on exit
        //   2. `--into <path>`   → that path, persistent. Refuse if it exists.
        //   3. (no flag)         → `./<repo>/` in cwd, persistent. Refuse if it exists.
        //
        // Refuse-by-default on existing paths to protect uncommitted work
        // and prevent surprising clobbers. The error message points at the
        // available escape hatches.
        //
        // _clone_guard holds the TempDir handle in mode 1 so Drop runs on
        // function exit, keeping the directory alive for the run. Modes 2
        // and 3 set it to None — the user owns cleanup.
        let _clone_guard: Option<tempfile::TempDir>;
        let clone_target = run_target
            .as_ref()
            .filter(|_| skills_failure.is_none() && provider_failure.is_none());
        let workspace_path: std::path::PathBuf = match clone_target {
            Some(crate::run_target::RunTarget::Repo {
                platform,
                owner,
                repo,
                ..
            })
            | Some(crate::run_target::RunTarget::Pr {
                platform,
                owner,
                repo,
                ..
            }) => {
                let r = rupu_scm::RepoRef {
                    platform: *platform,
                    owner: owner.clone(),
                    repo: repo.clone(),
                };
                let (_account, conn) = scm_registry.repo_for(&r, Some(pwd.as_path()), None)?;

                let continuing = args.continue_from.is_some();
                if let Some(dest) =
                    continued_checkout(&pwd, repo, args.into.as_deref(), args.tmp, continuing)
                {
                    eprintln!("  reusing {}/{} at {}", owner, repo, dest.display());
                    _clone_guard = None;
                    dest
                } else {
                    let (dest, guard) =
                        resolve_clone_dest(&pwd, repo, args.into.as_deref(), args.tmp)?;
                    // Brief progress line on stderr so the user knows where
                    // the clone is landing — the LineStreamPrinter rail has
                    // already printed `▶ <agent>` on stdout and we don't want
                    // to break its visual flow with a clone-progress line in
                    // the middle.
                    eprintln!("  cloning {}/{} → {}", owner, repo, dest.display());
                    conn.clone_to(&r, &dest).await?;
                    _clone_guard = guard;
                    dest
                }
            }
            _ => {
                _clone_guard = None;
                pwd.clone()
            }
        };

        let mode_str = mode.as_str();

        // Run-store, hoisted above the dispatcher so it can back both the
        // dispatcher (below) and the run.json write further down — a single
        // `RunStore` instance for the whole `run_inner` call, never two.
        let runs_root = global.join("runs");
        let run_store = Arc::new(rupu_orchestrator::RunStore::new(runs_root.clone()));

        // Engagement selection: resolve the chosen profile(s) into the active
        // set and carry it on the write options, so report_finding routes/gates
        // and asset_mark is offered. Empty selection = the native code path.
        let mut findings_base = crate::findings_opts::base_options(&global, &cfg.findings);
        findings_base.engagement = crate::findings_opts::resolve_engagement(
            &global,
            &workspace_path,
            &args.engagement_profiles,
        )?;
        let assembler = Arc::new(assembler.with_findings(findings_base));

        // A run joining a message space: an agentiflow's pool unit (its
        // bus and findings scope), or a child sharing its parent's space.
        // Every other `rupu run` is standalone and has a space of its own.
        let caps = rupu_runtime::services::messaging::caps(&cfg);
        let (origin, space_bus) = match space {
            Some((flow_dir, participant)) if is_flow_space(&flow_dir) => {
                let services = rupu_agentiflow::FlowUnitServices::for_participant(
                    &flow_dir,
                    &participant,
                    caps,
                );
                (
                    rupu_runtime::assembly::Origin::FlowUnit {
                        flow_id: services.flow_id,
                        flow_dir,
                        participant,
                    },
                    Some(services.message_bus),
                )
            }
            Some((dir, participant)) => (
                rupu_runtime::assembly::Origin::Standalone,
                Some(Arc::new(
                    rupu_fleet::Bus::open(&dir, participant).with_caps(caps),
                )),
            ),
            None => {
                // A continued run keeps the space of the run it continues.
                if let Some(prior) = args.continue_from.as_deref().filter(|p| !p.starts_with("sub_")) {
                    if let Err(e) = rupu_runtime::services::messaging::adopt_space(&global, prior, &run_id) {
                        warn!(error = %e, prior, "could not carry the continued run's message space over");
                    }
                }
                (rupu_runtime::assembly::Origin::Standalone, None)
            }
        };
        let workspace = rupu_runtime::assembly::WorkspaceBinding {
            id: ws.id.clone(),
            path: workspace_path.clone(),
        };

        // Children: `dispatch` starts them under this run (sub-agents under
        // `<runs>/<run_id>/sub/`), named from this run's namer, recorded in
        // `<runs>/<run_id>/children.jsonl` and charged to this run's usage
        // ledger. No event sink — bare `rupu run` uses the
        // `LineStreamPrinter`, which renders children from the parent
        // transcript's tool calls.
        let launcher = rupu_launch::Launchers::local(&global, &assembler.context().config)?
            .launcher(
                Arc::clone(&assembler),
                Arc::clone(&run_store),
                None,
                Some(rupu_codename::SharedNamer::open_or_init(
                    runs_root.join(&run_id).join("codenames.json"),
                    || {
                        let mut n = rupu_codename::CrewNamer::new(codename.crew.clone());
                        if let Some(seg) = codename.segments.last() {
                            n.seed_role(&spec.name, &seg.role);
                        }
                        n
                    },
                )),
            );

        let backend_id = "local_checkout".to_string();
        let repo_ref = standalone_repo_ref(run_target.as_ref(), &workspace_path);
        let issue_ref = standalone_issue_ref(run_target.as_ref());
        let workspace_strategy =
            standalone_workspace_strategy(run_target.as_ref(), &workspace_path, args.tmp);
        let worker_ctx =
            crate::cmd::workflow::default_execution_worker_context(WorkerKind::Cli, None);
        let worker_record = crate::cmd::workflow::upsert_worker_record(
            &global,
            &worker_ctx,
            &backend_id,
            mode_str,
            repo_ref.as_deref(),
        )?;
        let metadata = StandaloneRunMetadata {
            version: StandaloneRunMetadata::VERSION,
            run_id: run_id.clone(),
            session_id: None,
            archived_at: None,
            workspace_path: canonicalize_if_exists(&workspace_path),
            project_root: project_root.clone(),
            repo_ref,
            issue_ref,
            backend_id,
            worker_id: Some(worker_record.worker_id.clone()),
            trigger_source: "run_cli".into(),
            target: if run_target.is_some() {
                args.target.clone()
            } else {
                None
            },
            workspace_strategy,
            // Captured here, before the agent loop starts — the liveness signal
            // `rupu transcript archive|delete` checks (I4: an in-flight run must
            // not be labelled done and deleted mid-write).
            pid: Some(std::process::id()),
        };
        write_metadata(&metadata_path_for_run(&transcripts, &run_id), &metadata)?;

        let permission = if launched {
            PermissionPolicy::unattended(mode)
        } else {
            permission_policy(
                mode,
                Some(printer.multi_handle()),
                workspace_path.display().to_string(),
            )
        };

        let mut prompt = rupu_agent::UserTurn::new(slash.prompt.clone());
        if !slash.invoked.is_empty() && skills_failure.is_none() {
            let (skills, invoked, text) = (resolved_skills.clone(), slash.invoked, slash.prompt);
            let (message, loads) = tokio::task::spawn_blocking(move || {
                rupu_agent::operator_turn(skills.as_deref(), &invoked, &text)
            })
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))?;
            prompt.message = message;
            prompt.operator_loads = loads;
        }
        match resume_from.take() {
            None => {}
            // A continuation the operator gave a prompt: the prompt (with any
            // skills it invoked) follows the note its prior run's end calls
            // for, in one user turn.
            Some(ResumeFrom::Prompted(prepared)) => {
                rupu_agent::continuation::apply_prompted_continuation(
                    &mut prompt,
                    prepared,
                    &provider_name,
                    &model_name,
                );
            }
            // A failed run continued on another model: the note says why the
            // last attempt stopped and what this one runs on.
            Some(ResumeFrom::Noted {
                messages,
                seed_source,
                stopped_on: Some(stopped_on),
                loaded_skills,
            }) => {
                let note = rupu_agent::recovery::recovery_retry_note(
                    &stopped_on.title,
                    &provider_name,
                    &model_name,
                );
                rupu_agent::continuation::apply_continuation_with(
                    &mut prompt,
                    messages,
                    seed_source,
                    loaded_skills,
                    note,
                );
            }
            Some(ResumeFrom::Noted {
                messages,
                seed_source,
                stopped_on: None,
                loaded_skills,
            }) => {
                rupu_agent::continuation::apply_continuation(
                    &mut prompt,
                    messages,
                    seed_source,
                    loaded_skills,
                );
            }
        }

        let launch = rupu_runtime::assembly::LaunchSpec {
            agent: spec.clone(),
            origin,
            run_id: run_id.clone(),
            transcript_path: transcript_path.clone(),
            codename: Some(codename.to_string()),
            prompt,
            workspace,
            mode: permission.mode(),
            ceiling: None,
            prompter: permission.prompter().cloned(),
            overrides,
            stream: rupu_agent::StreamOpts {
                no_stream: args.no_stream,
                // Suppress the agent runner's inline stdout writes; the CLI's
                // line-stream printer reads tokens from the JSONL transcript
                // instead. This prevents duplicate output when the printer is
                // active and ensures clean output when stdout is piped.
                suppress_stdout: true,
                on_stream_event: None,
            },
            hooks: Default::default(),
            pause: None,
            services: rupu_runtime::assembly::LaunchServices {
                launcher: Some(launcher.clone()),
                workflow_generator: Some(launcher),
                netflow: Some(netflow_sink.clone()),
                message_bus: space_bus,
                provider: prepared,
                skills: resolved_skills,
                ..Default::default()
            },
            collectors: Vec::new(),
            link: launch_link.clone(),
        };
        // A run that cannot be assembled (its provider does not build, its
        // grant fails, its skills don't resolve) is a failed run: recorded in
        // run.json like any other failure, not an early exit. One whose
        // provider did not build also writes the transcript a run whose first
        // call failed would, carrying the error and its `rupu auth login`
        // hint.
        let assembled = match (provider_failure, skills_failure) {
            (Some(e), _) => Err(e.record_unstarted(rupu_agent::UnstartedRun {
                transcript_path: &transcript_path,
                run_id: &run_id,
                workspace_id: &ws.id,
                agent: &spec.name,
                provider: &provider_name,
                model: &model_name,
                mode: launch.mode,
                codename: launch.codename.as_deref(),
                customer: assembler.context().customer.as_deref(),
                system_prompt: Some(&rupu_runtime::assembly::system_prompt_for(
                    &launch.agent,
                    &launch.overrides,
                    None,
                )),
                prompt: &launch.prompt,
                launch_skills: &launch.overrides.skills,
                launch_preload_skills: &launch.overrides.preload_skills,
                launch_args: &launch.overrides.launch_args,
            })),
            (None, None) => assembler.assemble(launch).await.map_err(|e| e.into_run_error()),
            (None, Some(e)) => Err(match (e.into_run_error(), &skills_carried_from) {
                (rupu_agent::RunError::Preflight(m), Some(prev)) => {
                    rupu_agent::RunError::Preflight(format!(
                        "{m}\n  The launch skills ({}) came from run {prev}, which this run \
                         continues; pass --skill or --preload-skill to name others.",
                        launch_flags(&launch_skills)
                    ))
                }
                (e, _) => e,
            }),
        };

        // Spawn the agent in a background task and tail the transcript with
        // the line-stream printer while it runs.
        let transcript_path_for_printer = transcript_path.clone();
        let run_id_for_printer = run_id.clone();
        let spec_name_for_printer = spec.name.clone();

        // Capture the run start time before spawning so run.json has an accurate
        // started_at regardless of how long setup takes.
        let started_at = chrono::Utc::now();

        // Run the agent. The printer reads from the JSONL transcript file;
        // since the agent is async and the printer is sync, we run the
        // printer in a background thread that polls the transcript while
        // the tokio task drives the agent.
        // A continued run takes on the children the interrupted one was
        // given before its first turn (W7): same handles, continued or
        // restored as they ended.
        let continues = args.continue_from.clone();
        let agent_task = tokio::spawn(async move {
            match assembled {
                Ok(run) => {
                    let ctx = &run.opts.tool_context;
                    if let (Some(prior), Some(launcher)) = (&continues, &ctx.services.launcher) {
                        launcher.continue_children(prior, ctx).await;
                    }
                    run.run().await.result
                }
                Err(e) => Err(e),
            }
        });

        // Tail the transcript in this thread, reusing the printer from
        // the agent_header above so we don't construct a second
        // MultiProgress that would double-render the bottom-row ticker.
        {
            printer.step_start(&spec_name_for_printer, None, None, None);
            let mut tailer = crate::output::TranscriptTailer::new(&transcript_path_for_printer);
            // Live `⇡in ⇣out · $cost` status from the transcript's `Usage`
            // events (TTY only — `usage_live` prints nothing to a pipe),
            // then a priced closing footer.
            let mut usage = LiveUsageTally::default();
            let mut footer_printed = false;

            loop {
                // Sampled BEFORE draining, so the drain below sees every
                // event the finished task wrote — the closing `RunComplete`
                // included — before the loop exits.
                let finished = agent_task.is_finished();
                for ev in tailer.drain() {
                    if footer_printed {
                        continue;
                    }
                    if usage.add(&cfg.pricing, &spec_name_for_printer, &ev) {
                        printer.usage_live(usage.input, usage.output, usage.cost);
                        continue;
                    }
                    match &ev {
                        rupu_transcript::Event::AssistantMessage { content, .. }
                            if !content.trim().is_empty() =>
                        {
                            render_assistant_output(&mut printer, content, prefs.live_view);
                        }
                        rupu_transcript::Event::ToolCall { tool, input, .. } => {
                            let summary =
                                crate::output::workflow_printer::tool_summary(tool, input);
                            printer.tool_call(tool, &summary);
                        }
                        rupu_transcript::Event::RunComplete {
                            status,
                            total_tokens,
                            duration_ms,
                            error,
                            ..
                        } => {
                            footer_printed = true;
                            let dur = std::time::Duration::from_millis(*duration_ms);
                            match status {
                                rupu_transcript::RunStatus::Ok => {
                                    printer.step_done_priced(
                                        &run_id_for_printer,
                                        dur,
                                        usage.footer(*total_tokens),
                                    );
                                }
                                _ => {
                                    let reason = error.as_deref().unwrap_or("unknown");
                                    printer.step_failed(&run_id_for_printer, reason);
                                }
                            }
                        }
                        rupu_transcript::Event::Outcome { .. }
                        | rupu_transcript::Event::Recovery { .. }
                        | rupu_transcript::Event::AssistantBlock { .. }
                        | rupu_transcript::Event::ToolApproval { .. } | rupu_transcript::Event::Unknown { .. } => {
                            crate::output::outcome_row::print_outcome_event(&mut printer, &ev);
                        }
                        _ => {}
                    }
                }

                if finished {
                    if !footer_printed {
                        // The task ended without a `RunComplete` (an error
                        // before the loop wrote one): close the frame with
                        // whatever spend was seen.
                        printer.step_done_priced(
                            &run_id_for_printer,
                            std::time::Duration::ZERO,
                            usage.footer(0),
                        );
                    }
                    break;
                }

                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }

        // Await the agent task; flatten only the JoinError so run.json is written
        // for both success and failure before propagating.
        let run_result = agent_task
            .await
            .map_err(|e| anyhow::anyhow!("agent task panicked: {e}"))?;
        // A run that ends badly can still return `Ok` (a max-turns bust, an
        // outcome the recovery ladder could not fix): fold it into the
        // failure path so it is recorded `Failed` and the command exits
        // non-zero. `rupu run` sets no pause token, and `terminal_error`
        // treats a cooperative pause as no failure anyway.
        let run_result = standalone_run_outcome(run_result);
        let success = run_result.is_ok();

        // Finish this run's netflow — flush the writer, write its `Dropped`
        // line, backfill from the transcript, each teed into a coordinator's
        // stream — BEFORE the record turns terminal: a coordinator pulls the
        // stream once it sees a terminal run.json, and a line written after
        // that would be missing from a copy it calls whole (spec 2026-10-14
        // remote netflow transport §N2).
        let finishing = netflow_for_body
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(n) = finishing {
            n.finish().await;
        }

        // Write run.json so the run is observable via RunStore and the mirror
        // can carry final_output back to the central control-plane.
        {
            let store = &run_store;
            let final_output = if success {
                Some(rupu_orchestrator::read_final_assistant_text(
                    &transcript_path,
                    true,
                    &run_id,
                    "agent",
                ))
            } else {
                None
            };
            let finished_at = chrono::Utc::now();
            // RunStatus is Copy so `status` remains usable after the struct literal.
            let status = if success {
                rupu_orchestrator::RunStatus::Completed
            } else {
                rupu_orchestrator::RunStatus::Failed
            };
            let error_message = run_result.as_ref().err().map(|f| f.message.clone());
            let cause = run_result
                .as_ref()
                .err()
                .and_then(|f| f.cause.as_deref().cloned());
            let rec = rupu_orchestrator::RunRecord {
                id: run_id.clone(),
                workflow_name: format!(
                    "{}{}",
                    rupu_orchestrator::AGENT_RUN_PREFIX,
                    spec.name
                ),
                status,
                inputs: std::collections::BTreeMap::new(),
                event: None,
                workspace_id: ws.id.clone(),
                workspace_path: workspace_path.clone(),
                transcript_dir: transcripts.clone(),
                started_at,
                finished_at: Some(finished_at),
                final_output: final_output.clone(),
                error_message: error_message.clone(),
                cause: cause.clone(),
                awaiting: Vec::new(),
                awaiting_step_id: None,
                approval_prompt: None,
                awaiting_since: None,
                expires_at: None,
                issue_ref: None,
                issue: None,
                parent_run_id: None,
                // "local_checkout" is intentional for standalone agent runs;
                // workflow runs use "local_worktree".
                backend_id: Some(metadata.backend_id.clone()),
                worker_id: Some(worker_record.worker_id.clone()),
                artifact_manifest_path: None,
                runner_pid: None,
                source_wake_id: None,
                active_step_id: None,
                active_step_kind: None,
                active_step_agent: None,
                active_step_transcript_path: None,
                resume_requested_at: None,
                resume_claimed_at: None,
                resume_claimed_by: None,
                resume_mode: None,
                resume_gate_id: None,
                resume_approver: None,
                resume_rerequested_at: None,
                reject_cleanup_pending: None,
                engagement_profiles: Vec::new(),
                // ISSUES.md I-24: `rupu run` has no on_reject cleanup path of
                // its own, but recording the launch mode here keeps this
                // record consistent with the workflow-run creation site.
                permission_mode: Some(mode_str.to_string()),
                loop_progress: Default::default(),
                gate_decisions: Vec::new(),
                system_prompt_suffix: None,
                codename: Some(codename.crew.clone()),
                // The customer this run's config was layered with — recorded
                // even when none (`null`), so a later assignment of the
                // project never re-attributes it.
                customer: Some(cfg_paths.customer_slug.clone()),
            };
            match store.create(rec, "") {
                Ok(_) => {}
                Err(rupu_orchestrator::RunStoreError::AlreadyExists(_)) => {
                    // --run-id was pre-assigned and create already wrote the stub;
                    // update it in-place with the terminal status + final_output.
                    match store.load(&run_id) {
                        Ok(mut loaded) => {
                            loaded.status = status;
                            loaded.finished_at = Some(finished_at);
                            loaded.final_output = final_output;
                            loaded.error_message = error_message;
                            loaded.cause = cause;
                            // A stub (a tunnel mirror's, or a reused id)
                            // knows no customer; this run does.
                            loaded.customer = Some(cfg_paths.customer_slug.clone());
                            // Under the run lock, on the blocking pool: a cancel
                            // that landed since the load is kept.
                            match store
                                .blocking(move |s| s.update_unless_cancelled(&loaded))
                                .await
                            {
                                Ok(true) => {}
                                Ok(false) => warn!(
                                    "the agent run was cancelled on disk while finishing; keeping that status"
                                ),
                                Err(e) => warn!(error = %e, "failed to update agent run.json"),
                            }
                        }
                        Err(e) => warn!(error = %e, "failed to load agent run for update"),
                    }
                }
                Err(e) => warn!(error = %e, "failed to write agent run.json"),
            }
        }

        // Print a brief footer.
        println!("transcript: {}", transcript_path.display());
        // Propagate agent failure so the CLI exits non-zero on a failed run.
        if let Err(failure) = run_result {
            anyhow::bail!(failure.message);
        }
        Ok(())
    }
    .await;

    // Flush the ledger — including the `Dropped` accounting line if
    // anything overflowed the channel — before the process exits, on
    // BOTH the success and failure paths above. `shutdown()` is the only
    // thing in this binary that guarantees the write lands before exit;
    // the writer task's periodic ticker (see `writer.rs`) is a safety net
    // for long-running daemons like `rupu cp serve`, not a substitute for
    // this for a one-shot CLI process that may exit within milliseconds
    // of the ticker's last check.
    let leftover = netflow.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(n) = leftover {
        n.finish().await;
    }

    body_result
}

/// The file in which a run recorded before `RunStart.launch_args` kept its
/// `--skill-bundle` manifest, for `--continue`. A run records it in its
/// command now.
const SKILL_BUNDLE_FILE: &str = "skill_bundle.json";

/// A `--skill-bundle` manifest; `from` names where it came from in an error.
fn parse_skill_bundle(
    json: &str,
    from: &str,
) -> anyhow::Result<rupu_skills::ship::SkillBundleManifest> {
    let m: rupu_skills::ship::SkillBundleManifest = serde_json::from_str(json)
        .map_err(|e| anyhow::anyhow!("{from}: not a skill manifest: {e}"))?;
    m.validate().map_err(|e| anyhow::anyhow!("{from}: {e}"))?;
    Ok(m)
}

/// What `--continue` carries over from a run with no recorded command (one
/// recorded before `RunStart.launch_args`, or a sub-agent's) into this run's
/// command, which it then records: the skill bundle the run saved, unless
/// this launch passes one (a sub-run has none), and its launch skills,
/// unless this launch names its own. `true` when skills were carried.
fn carry_unrecorded(
    global: &Path,
    prev: &str,
    transcript: &Path,
    args: &mut Args,
) -> anyhow::Result<bool> {
    use anyhow::Context;
    if args.skill_bundle.is_none() && !prev.starts_with("sub_") {
        let file = global.join("runs").join(prev).join(SKILL_BUNDLE_FILE);
        args.skill_bundle = match std::fs::read_to_string(&file) {
            Ok(json) => {
                parse_skill_bundle(&json, &file.display().to_string())?;
                Some(json)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        };
    }
    if let Some(selected) = &args.launch_lists {
        let skills_inherit = !args.explicit.has("skills") && selected.skills.is_none();
        let preload_inherit =
            !args.explicit.has("preload_skills") && selected.preload_skills.is_none();
        if !skills_inherit && !preload_inherit {
            return Ok(false);
        }
        let (skills, preload) = rupu_agent::continuation::launch_skills(transcript)?;
        let carried =
            (skills_inherit && !skills.is_empty()) || (preload_inherit && !preload.is_empty());
        if skills_inherit {
            args.skills = skills;
        }
        if preload_inherit {
            args.preload_skills = preload;
        }
        return Ok(carried);
    }
    if !args.skills.is_empty() || !args.preload_skills.is_empty() {
        return Ok(false);
    }
    (args.skills, args.preload_skills) = rupu_agent::continuation::launch_skills(transcript)?;
    Ok(!args.skills.is_empty() || !args.preload_skills.is_empty())
}

/// The transcript of the run `--continue <prev>` continues: a sub-agent's
/// lives under the run that dispatched it (`<runs>/<parent>/sub/<sub_id>/`),
/// wherever that is; any other is in this project's transcripts dir.
fn continued_transcript(
    global: &Path,
    transcripts: &Path,
    prev: &str,
) -> anyhow::Result<std::path::PathBuf> {
    if !prev.starts_with("sub_") {
        return Ok(transcripts.join(format!("{prev}.jsonl")));
    }
    rupu_orchestrator::RunStore::new(global.join("runs"))
        .find_sub_run(prev)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no sub-run `{prev}` under {}",
                global.join("runs").display()
            )
        })
}

/// `skills` / `preload_skills` entries as the `rupu run` flags that name
/// them.
fn launch_flags((skills, preload): &(Vec<String>, Vec<String>)) -> String {
    let skills = skills.iter().map(|s| format!("--skill {s}"));
    let preload = preload.iter().map(|s| format!("--preload-skill {s}"));
    skills.chain(preload).collect::<Vec<_>>().join(" ")
}

/// What `rupu run --continue` picks up.
enum ResumeFrom {
    /// A continuation with no prompt: the rebuilt conversation, the
    /// transcript it is seeded from, — for a failed run continued on another
    /// model — the outcome it failed on, and the skills the conversation had
    /// loaded. The run is sent only a note.
    Noted {
        messages: Vec<rupu_providers::types::Message>,
        seed_source: std::path::PathBuf,
        stopped_on: Option<rupu_transcript::OutcomeRecord>,
        loaded_skills: Vec<rupu_agent::LoadedSkill>,
    },
    /// A continuation the operator gave a prompt.
    Prompted(rupu_agent::continuation::PromptedContinuation),
}

/// A standalone run that did not do its job: the text recorded as the run's
/// `error_message` and printed by the command, and the outcome it failed on.
#[derive(Debug)]
struct RunFailure {
    message: String,
    cause: Option<Box<rupu_transcript::OutcomeRecord>>,
}

/// Fold a run's result into success or [`RunFailure`]. An `Ok` whose own
/// status failed ([`rupu_agent::RunResult::terminal_error`]) is a failure,
/// reported in the run's own words (`RunResult.error`, which carries the
/// rung-3 `--continue` hint); an `Err` gets its hint appended.
fn standalone_run_outcome(
    result: Result<rupu_agent::RunResult, rupu_agent::RunError>,
) -> Result<rupu_agent::RunResult, RunFailure> {
    match result {
        Ok(result) => match result.terminal_error() {
            None => Ok(result),
            Some(err) => Err(RunFailure {
                message: result.error.clone().unwrap_or_else(|| err.to_string()),
                cause: err.cause().map(Box::new),
            }),
        },
        // An outcome the ladder ran out on carries its rung-3 hint apart from
        // the error text; the operator reads both.
        Err(err) => Err(RunFailure {
            message: match err.hint() {
                Some(hint) => format!("{err}; {hint}"),
                None => err.to_string(),
            },
            cause: err.cause().map(Box::new),
        }),
    }
}

fn render_assistant_output(
    printer: &mut crate::output::LineStreamPrinter,
    content: &str,
    view_mode: LiveViewMode,
) {
    match view_mode {
        LiveViewMode::Full => printer.assistant_chunk(content),
        LiveViewMode::Focused => printer.sideband_event(
            crate::output::palette::Status::Active,
            "assistant output",
            Some(&truncate_single_line(content, 100)),
        ),
        LiveViewMode::Compact => {}
    }
}

fn truncate_single_line(content: &str, max_chars: usize) -> String {
    let trimmed = content
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut out = String::new();
    for ch in trimmed.chars().take(max_chars) {
        out.push(ch);
    }
    if trimmed.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub(crate) fn canonicalize_if_exists(path: &Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn standalone_repo_ref(
    run_target: Option<&crate::run_target::RunTarget>,
    workspace_path: &Path,
) -> Option<String> {
    match run_target {
        Some(crate::run_target::RunTarget::Repo {
            platform,
            owner,
            repo,
            ..
        })
        | Some(crate::run_target::RunTarget::Pr {
            platform,
            owner,
            repo,
            ..
        }) => Some(format!("{platform}:{owner}/{repo}")),
        Some(crate::run_target::RunTarget::Issue {
            tracker, project, ..
        }) => Some(format!("{tracker}:{project}")),
        None => crate::cmd::issues::autodetect_repo_from_path(workspace_path)
            .ok()
            .map(|repo| crate::cmd::issues::canonical_repo_ref(&repo)),
    }
}

pub(crate) fn standalone_issue_ref(
    run_target: Option<&crate::run_target::RunTarget>,
) -> Option<String> {
    match run_target {
        Some(crate::run_target::RunTarget::Issue {
            tracker,
            project,
            number,
        }) => Some(format!("{tracker}:{project}/issues/{number}")),
        _ => None,
    }
}

pub(crate) fn standalone_workspace_strategy(
    run_target: Option<&crate::run_target::RunTarget>,
    workspace_path: &Path,
    tmp: bool,
) -> Option<String> {
    let value = match run_target {
        Some(crate::run_target::RunTarget::Repo { .. })
        | Some(crate::run_target::RunTarget::Pr { .. })
            if tmp =>
        {
            "temporary_clone"
        }
        Some(crate::run_target::RunTarget::Repo { .. })
        | Some(crate::run_target::RunTarget::Pr { .. }) => "direct_clone",
        _ if crate::cmd::issues::autodetect_repo_from_path(workspace_path).is_ok() => {
            "direct_checkout"
        }
        _ => "direct_workspace",
    };
    Some(value.into())
}

/// The permission policy of an interactive `rupu run`: `ask` gets the TTY
/// prompter; the other modes need no operator.
pub(crate) fn permission_policy(
    mode: PermissionMode,
    multi: Option<indicatif::MultiProgress>,
    workspace: String,
) -> PermissionPolicy {
    let prompter: Option<Arc<dyn Prompter>> = match mode {
        PermissionMode::Ask => Some(Arc::new(TtyPrompter {
            multi,
            workspace,
            serial: std::sync::Mutex::new(()),
        })),
        PermissionMode::Bypass | PermissionMode::Readonly => None,
    };
    PermissionPolicy::new(mode, prompter)
}

/// Resolve where to clone a `<platform>:<owner>/<repo>` target. Returns
/// `(destination_path, optional_tempdir_guard)`. The guard, when
/// `Some`, must be held alive for the duration of the run so its Drop
/// (which deletes the directory) doesn't fire early.
///
/// Three modes, in priority order:
///   1. `tmp == true`              → fresh `tempfile::TempDir`
///   2. `into = Some(p)`           → `p`, persistent. Must not exist.
///   3. (default)                  → `cwd / <repo>`, persistent. Must not exist.
///
/// Modes 2 and 3 refuse-by-default on existing paths to protect
/// uncommitted work; the error message points at `--into`, `--tmp`,
/// or removing the existing directory as escape hatches.
pub(crate) fn resolve_clone_dest(
    cwd: &std::path::Path,
    repo: &str,
    into: Option<&std::path::Path>,
    tmp: bool,
) -> anyhow::Result<(std::path::PathBuf, Option<tempfile::TempDir>)> {
    if tmp {
        let td = tempfile::tempdir()?;
        let path = td.path().to_path_buf();
        return Ok((path, Some(td)));
    }
    let dest = clone_path(cwd, repo, into);
    if dest.exists() {
        anyhow::bail!(
            "{} already exists; pass `--into <dir>` to clone elsewhere, \
             `--tmp` for a throwaway clone, or remove the directory first",
            dest.display()
        );
    }
    Ok((dest, None))
}

/// Where a persistent clone lands: `into`, else `cwd/<repo>`.
fn clone_path(cwd: &Path, repo: &str, into: Option<&Path>) -> std::path::PathBuf {
    into.map_or_else(|| cwd.join(repo), Path::to_path_buf)
}

/// The checkout a continued run reuses instead of cloning: the one its
/// original run cloned, at the destination its restored `--into` (or the
/// default `./<repo>/`) names, when it is still there. `--tmp` clones afresh,
/// as the original did. A fresh run reuses nothing: [`resolve_clone_dest`]
/// refuses an existing destination.
fn continued_checkout(
    cwd: &Path,
    repo: &str,
    into: Option<&Path>,
    tmp: bool,
    continuing: bool,
) -> Option<std::path::PathBuf> {
    let dest = clone_path(cwd, repo, into);
    (continuing && !tmp && dest.exists()).then_some(dest)
}

/// A `rupu run` agent's running spend, accumulated from the transcript
/// `Usage` events the tail loop already reads — compaction summariser calls
/// included, since they are billed. Each event is priced on its own
/// provider/model (a mid-run model swap prices correctly) and cache read /
/// write counts, with the agent as the pricing fallback key, at today's
/// price ([`rupu_config::pricing::lookup`]): the tail reads each event as
/// the run writes it, so the call was made now. (The run's usage ledger,
/// which reports read later, dates each call by its own `at`.)
#[derive(Debug, Default, Clone, PartialEq)]
struct LiveUsageTally {
    input: u64,
    output: u64,
    /// Sum over priced events; `None` until one has a price.
    cost: Option<f64>,
}

impl LiveUsageTally {
    /// Fold `ev` in when it is a `Usage` event; `true` when it was.
    fn add(
        &mut self,
        pricing: &rupu_config::PricingConfig,
        agent: &str,
        ev: &rupu_transcript::Event,
    ) -> bool {
        if !matches!(ev, rupu_transcript::Event::Usage { .. }) {
            return false;
        }
        let Some((provider, model, call)) = rupu_transcript::call_usage(ev.clone()) else {
            return false;
        };
        let t = call.tokens;
        self.input += t.input;
        self.output += t.output;
        if let Some(price) = rupu_config::pricing::lookup(pricing, &provider, &model, agent) {
            // Priced per call, so a call past the model's long-context
            // boundary bills at its long tier.
            let c = price.cost_usd_call(&rupu_config::CallTokens {
                input: t.input,
                output: t.output,
                cached: t.cached,
                cache_write: t.cache_write,
                cache_write_long: t.cache_write_long,
            });
            self.cost = Some(self.cost.unwrap_or(0.0) + c.usd);
        }
        true
    }

    /// The closing footer's spend. `run_complete_tokens` (the transcript's
    /// own total) stands in only when no `Usage` event was seen.
    fn footer(&self, run_complete_tokens: u64) -> crate::output::printer::StepUsage {
        let tokens = self.input + self.output;
        crate::output::printer::StepUsage {
            tokens: if tokens > 0 {
                tokens
            } else {
                run_complete_tokens
            },
            cost: self.cost,
        }
    }
}

/// The operator prompt of an interactive `ask` run: asks on stderr, reads
/// stdin. `PermissionPolicy` only calls it for a write or external call.
///
/// Prompts via [`rupu_agent::PermissionPrompt::for_stdio`]. One prompter is
/// shared by the run and every sub-agent it dispatches (D7), so prompts are
/// serialized: parallel children ask one at a time.
struct TtyPrompter {
    /// Clone of the printer's `MultiProgress`. When `Some`, the
    /// permission prompt suspends the spinner via
    /// `MultiProgress::suspend` so the spinner's `\r`-based redraw
    /// on stdout doesn't clobber the prompt the agent runtime just
    /// wrote to stderr. (`\r` is a cursor-level operation; it moves
    /// the same physical cursor that stderr writes are using.)
    /// `None` = no spinner active (non-TTY / test) — prompt directly.
    multi: Option<indicatif::MultiProgress>,
    /// The workspace shown on the prompt line.
    workspace: String,
    serial: std::sync::Mutex<()>,
}

impl Prompter for TtyPrompter {
    fn ask(&self, req: &PromptRequest<'_>) -> PromptAnswer {
        let _one_at_a_time = self.serial.lock().unwrap_or_else(|p| p.into_inner());
        let do_prompt = || {
            let mut stderr = std::io::stderr();
            let mut prompt = rupu_agent::PermissionPrompt::for_stdio(&mut stderr);
            prompt.ask(req.tool, req.input, &self.workspace)
        };
        let answer = match &self.multi {
            Some(m) => m.suspend(do_prompt),
            None => do_prompt(),
        };
        // A prompt that can't be read can't be answered: stop the run
        // rather than guess.
        answer.unwrap_or_else(|e| {
            warn!(error = %e, "permission prompt failed; stopping the run");
            PromptAnswer::Stop
        })
    }
}

/// The legacy `RUPU_CODENAME` (read for one release after `--codename`
/// replaced it, so in-flight detached runs and SSH remotes launched by an
/// older coordinator keep their names) counts only for a placed launch,
/// which always passes the coordinator-minted `--run-id` too. A bare `rupu
/// run` ignores it, so an ambient `RUPU_CODENAME` left in a user's shell
/// can't stamp one name on every run they start. `--codename` has no such
/// condition: a flag can't be ambient.
pub(crate) fn placed_codename_override(
    run_id_supplied: bool,
    env: Option<String>,
) -> Option<String> {
    env.filter(|_| run_id_supplied)
}

/// Codename for a standalone `rupu run` without `--codename`: the legacy
/// `RUPU_CODENAME` from an older coordinator (see
/// [`placed_codename_override`]); otherwise the run is its own crew.
pub(crate) fn standalone_codename(
    run_id: &str,
    agent: &str,
    env_override: Option<String>,
) -> rupu_codename::Codename {
    env_override
        .and_then(|s| s.parse::<rupu_codename::Codename>().ok())
        .filter(|c| !c.segments.is_empty())
        .unwrap_or_else(|| {
            rupu_codename::Codename::crew_only(rupu_codename::crew_for(run_id))
                .child(rupu_codename::role_word(agent), None)
        })
}

/// Write a run's coverage-stream begin line. A failure is logged, never
/// returned: a coverage problem must not fail the run.
fn start_coverage_stream(coverage_stream: &std::path::Path, run_id: &str) {
    if let Err(e) = rupu_coverage::write_stream_begin(coverage_stream, run_id) {
        warn!(
            error = %e,
            path = %coverage_stream.display(),
            "could not start this run's coverage stream; a coordinator will report its coverage as not collected"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `rupu run` stopped by SIGTERM records the stop as its run's typed
    /// cause, so nothing reads it as a failure of its own.
    #[test]
    fn a_signal_stopped_run_records_the_stop_as_its_cause() {
        let failure = standalone_run_outcome(Err(rupu_agent::RunError::Terminating))
            .err()
            .expect("a failure");
        assert_eq!(
            failure
                .cause
                .as_deref()
                .and_then(rupu_transcript::StopCause::of),
            Some(rupu_transcript::StopCause::StoppedBySignal)
        );
    }

    fn launch_args(argv: &[&str]) -> Result<Args, clap::Error> {
        parse_launch_args(argv.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn findings_profile_flag_parses_in_either_position() {
        use rupu_coverage::FindingProfile::{Full, Summary};
        let args = launch_args(&["sec", "--findings-profile", "summary", "--prompt", "p"]).unwrap();
        assert_eq!(args.findings_profile, Some(Summary));
        let args = launch_args(&["--findings-profile", "full", "sec"]).unwrap();
        assert_eq!(args.findings_profile, Some(Full));
        assert_eq!(args.agent, "sec");
        assert_eq!(launch_args(&["sec"]).unwrap().findings_profile, None);
    }

    #[test]
    fn skill_flags_parse_repeated_in_either_position() {
        let a = launch_args(&[
            "--skill",
            "pdf",
            "sec",
            "--preload-skill",
            "house-style",
            "--skill",
            "project:notes",
            "--prompt",
            "go",
        ])
        .unwrap();
        assert_eq!(a.agent, "sec");
        assert_eq!(
            a.skills,
            vec!["pdf".to_string(), "project:notes".to_string()]
        );
        assert_eq!(a.preload_skills, vec!["house-style".to_string()]);
    }

    #[test]
    fn message_space_flags_parse_together_under_both_spellings() {
        for (space, participant) in [
            ("--message-space", "--participant"),
            ("--fleet-run-dir", "--fleet-participant"),
        ] {
            let a = launch_args(&["unit", space, "/x/agentiflows/af_1", participant, "u"]).unwrap();
            assert_eq!(
                a.message_space.as_deref(),
                Some(Path::new("/x/agentiflows/af_1"))
            );
            assert_eq!(a.participant.as_deref(), Some("u"));
            assert!(space_pair(&a).unwrap().is_some());
        }
        let none = launch_args(&["unit"]).unwrap();
        assert!(space_pair(&none).unwrap().is_none());
        assert!(is_flow_space(Path::new("/g/agentiflows/af_1")));
        assert!(!is_flow_space(Path::new("/g/runs/run_1/messages")));
    }

    #[test]
    fn message_space_flags_refuse_one_without_the_other() {
        assert!(launch_args(&["unit", "--message-space", "/x"]).is_err());
        assert!(launch_args(&["unit", "--participant", "u"]).is_err());
        assert!(launch_args(&["unit", "--fleet-run-dir", "/x"]).is_err());
        // An `Args` built by hand is refused by `space_pair` too.
        let mut half = launch_args(&["unit"]).unwrap();
        half.participant = Some("u".into());
        let err = space_pair(&half).unwrap_err().to_string();
        assert!(err.contains("--message-space"), "{err}");
    }

    #[test]
    fn findings_profile_flag_rejects_an_unknown_profile() {
        let err = launch_args(&["sec", "--findings-profile", "brief"]).unwrap_err();
        assert!(err.to_string().contains("`full` or `summary`"), "{err}");
    }

    fn usage_event(
        model: &str,
        input: u32,
        output: u32,
        purpose: Option<&str>,
    ) -> rupu_transcript::Event {
        rupu_transcript::Event::Usage {
            provider: "anthropic".into(),
            model: model.into(),
            served_model: None,
            input_tokens: input,
            output_tokens: output,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: purpose.map(str::to_string),
        }
    }

    #[test]
    fn live_usage_tally_sums_every_usage_event_and_prices_each() {
        // Built-in price: $3 in / $15 out per Mtok.
        let pricing = rupu_config::PricingConfig::default();
        let mut tally = LiveUsageTally::default();
        assert!(tally.add(
            &pricing,
            "coder",
            &usage_event("claude-sonnet-4-6", 1_000_000, 0, None)
        ));
        // A compaction summariser call is billed spend: it counts too.
        assert!(tally.add(
            &pricing,
            "coder",
            &usage_event("claude-sonnet-4-6", 0, 1_000_000, Some("compaction"))
        ));
        assert_eq!((tally.input, tally.output), (1_000_000, 1_000_000));
        assert_eq!(tally.cost, Some(18.0));
        assert_eq!(
            tally.footer(0),
            crate::output::printer::StepUsage {
                tokens: 2_000_000,
                cost: Some(18.0)
            }
        );
    }

    #[test]
    fn live_usage_tally_prices_cache_writes_at_the_write_rate() {
        // Sonnet 4.6 built-in: $3 in / $15 out, $0.30 read, $3.75 write.
        // 1M prompt = 500k read + 300k write + 200k uncached; 100k output.
        let pricing = rupu_config::PricingConfig::default();
        let mut tally = LiveUsageTally::default();
        let ev = rupu_transcript::Event::Usage {
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            served_model: None,
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cached_tokens: 500_000,
            cache_write_tokens: 300_000,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: None,
        };
        assert!(tally.add(&pricing, "coder", &ev));
        let want = 0.2 * 3.0 + 0.5 * 0.30 + 0.3 * 3.75 + 0.1 * 15.0;
        assert!(
            (tally.cost.unwrap() - want).abs() < 1e-9,
            "{:?}",
            tally.cost
        );
    }

    #[test]
    fn live_usage_tally_unpriced_model_is_dash_not_zero() {
        let pricing = rupu_config::PricingConfig::default();
        let mut tally = LiveUsageTally::default();
        tally.add(
            &pricing,
            "coder",
            &usage_event("nonesuch-model-9", 500, 20, None),
        );
        assert_eq!(tally.cost, None);
        assert_eq!(tally.footer(0).tokens, 520);
        // Non-usage events are ignored.
        let other = rupu_transcript::Event::AssistantDelta {
            content: "hi".into(),
        };
        assert!(!tally.add(&pricing, "coder", &other));
    }

    #[test]
    fn live_usage_tally_footer_falls_back_to_run_complete_total() {
        // A transcript that carried no `Usage` events still reports the
        // `RunComplete` total — unpriced, never a made-up `$0.00`.
        let tally = LiveUsageTally::default();
        assert_eq!(
            tally.footer(321),
            crate::output::printer::StepUsage {
                tokens: 321,
                cost: None
            }
        );
    }

    #[test]
    fn standalone_codename_derives_or_honours_env() {
        let id = "run_01J9ZQ3K4M5N6P7Q8R9S0T1V2W";
        let derived = standalone_codename(id, "triage", None);
        assert_eq!(derived.to_string(), "jade-reef/numbat");
        let placed = standalone_codename(id, "triage", Some("cobalt-harbor/heron#412".into()));
        assert_eq!(placed.to_string(), "cobalt-harbor/heron#412");
        let junk = standalone_codename(id, "triage", Some("junk".into()));
        assert_eq!(junk.to_string(), "jade-reef/numbat");
    }

    #[test]
    fn rupu_codename_env_is_honoured_only_with_an_explicit_run_id() {
        let id = "run_01J9ZQ3K4M5N6P7Q8R9S0T1V2W";
        let env = || Some("cobalt-harbor/heron#412".to_string());
        // Ambient env, no --run-id: ignored, the run is its own crew.
        let bare = standalone_codename(id, "triage", placed_codename_override(false, env()));
        assert_eq!(bare.to_string(), "jade-reef/numbat");
        // Placed launch (--run-id + RUPU_CODENAME): the coordinator's name.
        let placed = standalone_codename(id, "triage", placed_codename_override(true, env()));
        assert_eq!(placed.to_string(), "cobalt-harbor/heron#412");
        assert_eq!(placed_codename_override(true, None), None);
    }

    #[test]
    fn classify_routes_list_to_list_action() {
        let action = classify(vec!["list".to_string()]).unwrap();
        assert!(
            matches!(action, RunAction::List { .. }),
            "`rupu run list` must classify as List, not Launch"
        );
    }

    #[test]
    fn classify_list_accepts_limit_flag() {
        let action = classify(vec![
            "list".to_string(),
            "--limit".to_string(),
            "10".to_string(),
        ])
        .unwrap();
        match action {
            RunAction::List { limit, .. } => assert_eq!(limit, 10),
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn classify_still_launches_bare_agent_name() {
        let action = classify(vec!["my-agent".to_string()]).unwrap();
        assert!(
            matches!(action, RunAction::Launch(_)),
            "a bare agent name must still Launch — `list` is the only new reserved token"
        );
    }

    #[test]
    fn classify_routes_show_to_show_action() {
        let action = classify(vec!["show".to_string(), "run_abc".to_string()]).unwrap();
        match action {
            RunAction::Show { run_id } => assert_eq!(run_id, "run_abc"),
            other => panic!("expected Show, got {other:?}"),
        }
    }

    #[test]
    fn classify_still_launches_an_agent_named_like_a_verb_prefix() {
        // `show` joins pause/resume/list as a reserved FIRST token, but a bare
        // agent name must still Launch.
        let action = classify(vec!["my-agent".to_string()]).unwrap();
        assert!(matches!(action, RunAction::Launch(_)));
    }

    /// Build a `RunListRow` for tests without going through
    /// `RunListRow::with_usage` (which needs a `RunStore` + transcripts on
    /// disk) — `RunListRow::from(&RunRecord)` gives zeroed usage/turns/
    /// duration, which is fine for the serialization-shape assertions here.
    fn sample_row(
        started_at: chrono::DateTime<chrono::Utc>,
        finished_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> rupu_cp::api::runs::RunListRow {
        let rec = rupu_orchestrator::RunRecord {
            customer: None,
            id: "run_01".into(),
            workflow_name: "nightly".into(),
            status: rupu_orchestrator::RunStatus::Completed,
            inputs: Default::default(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: std::path::PathBuf::new(),
            transcript_dir: std::path::PathBuf::new(),
            started_at,
            finished_at,
            final_output: None,
            error_message: None,
            awaiting: Vec::new(),
            awaiting_step_id: None,
            approval_prompt: None,
            awaiting_since: None,
            expires_at: None,
            issue_ref: None,
            issue: None,
            parent_run_id: None,
            backend_id: None,
            worker_id: None,
            artifact_manifest_path: None,
            runner_pid: None,
            source_wake_id: None,
            active_step_id: None,
            active_step_kind: None,
            active_step_agent: None,
            active_step_transcript_path: None,
            resume_requested_at: None,
            resume_claimed_at: None,
            resume_claimed_by: None,
            resume_mode: None,
            resume_gate_id: None,
            resume_approver: None,
            resume_rerequested_at: None,
            reject_cleanup_pending: None,
            engagement_profiles: Vec::new(),
            permission_mode: None,
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        };
        rupu_cp::api::runs::RunListRow::from(&rec)
    }

    #[test]
    fn run_list_row_serializes_rfc3339_and_trigger() {
        let started_at: chrono::DateTime<chrono::Utc> = "2026-07-16T14:02:11Z".parse().unwrap();
        let finished_at: chrono::DateTime<chrono::Utc> = "2026-07-16T14:09:02Z".parse().unwrap();
        let row = sample_row(started_at, Some(finished_at));
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["id"], "run_01");
        // No trigger/event/source_wake_id set on the record → "manual".
        assert_eq!(v["trigger"], "manual");
        // RFC-3339 is required for the lexicographic merge sort in rupu-cp.
        assert!(
            v["started_at"].as_str().unwrap().contains('T'),
            "started_at must be RFC-3339, not space-separated"
        );
        // usage/turns/duration_ms must be present (not omitted) — a row
        // missing these blanks the whole web UI (it reads them unguarded).
        assert!(v.get("usage").is_some(), "usage field must be present");
        assert!(v.get("turns").is_some(), "turns field must be present");
        assert!(
            v.as_object().unwrap().contains_key("duration_ms"),
            "duration_ms field must be present"
        );
    }

    #[test]
    fn run_list_row_timestamps_match_rupu_cp_wire_format() {
        // rupu-cp merges local + remote rows with a LEXICOGRAPHIC compare on
        // started_at. If this emits `+00:00` while rupu-cp's RunListRow emits
        // `Z`, every remote row sorts older than it is. Pin the format.
        //
        // `RunListRow.started_at` is `DateTime<Utc>` serialized by serde
        // (which emits a `Z` suffix), not `.to_rfc3339()` (which emits
        // `+00:00`) — so this should hold for free now that the CLI emits
        // `rupu_cp::api::runs::RunListRow` directly instead of a hand-rolled
        // parallel shape. Assert it still does.
        let t: chrono::DateTime<chrono::Utc> = "2026-07-16T07:00:59.397407Z".parse().unwrap();
        let row = sample_row(t, Some(t));
        let v = serde_json::to_value(&row).unwrap();
        let started = v["started_at"].as_str().unwrap();
        assert!(
            started.ends_with('Z'),
            "must serialize with a Z suffix, got {started}"
        );
        assert!(
            !started.contains("+00:00"),
            "must NOT use .to_rfc3339()'s +00:00 offset — it sorts before 'Z': {started}"
        );
    }

    /// I-21: a malformed `config.toml` must fail `rupu run list`/`rupu run
    /// show` rather than silently substituting `PricingConfig::default()`
    /// and printing a cost figure computed from the wrong rates as if it
    /// were authoritative.
    #[tokio::test]
    async fn malformed_config_surfaces_on_the_pricing_path() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let global = tmp.path().join("home");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("config.toml"), "not valid toml [[[").unwrap();

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);

        let list_result = list(10, None, None).await;
        let show_result = show("run_missing".to_string(), None).await;

        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }

        assert!(
            list_result.is_err(),
            "`rupu run list` must fail on a malformed config.toml, not fall back to default \
             pricing: {list_result:?}"
        );
        assert!(
            show_result.is_err(),
            "`rupu run show` must fail on a malformed config.toml, not fall back to default \
             pricing: {show_result:?}"
        );
    }

    /// Regression guard: a config.toml that simply doesn't exist yet (the
    /// common fresh-install case) must still resolve pricing defaults with
    /// no error — only a PRESENT-but-malformed file should fail the
    /// command.
    #[tokio::test]
    async fn missing_config_file_still_falls_back_without_erroring() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let global = tmp.path().join("home");
        std::fs::create_dir_all(&global).unwrap();
        // Deliberately no config.toml written under `global`.

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);

        let list_result = list(10, None, None).await;

        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }

        assert!(
            list_result.is_ok(),
            "a missing (not malformed) config.toml must not fail the command: {list_result:?}"
        );
    }
}

#[cfg(test)]
mod resolve_clone_dest_tests {
    use super::resolve_clone_dest;
    use std::path::Path;

    #[test]
    fn tmp_returns_a_guarded_tmpdir() {
        let cwd = Path::new("/tmp");
        let (dest, guard) = resolve_clone_dest(cwd, "rupu", None, true).unwrap();
        assert!(
            guard.is_some(),
            "tmp mode should hand back the TempDir guard"
        );
        assert!(dest.exists(), "TempDir should already exist on disk");
    }

    #[test]
    fn default_uses_cwd_repo_and_refuses_when_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let (dest, guard) = resolve_clone_dest(tmp.path(), "myrepo", None, false).unwrap();
        assert_eq!(dest, tmp.path().join("myrepo"));
        assert!(
            guard.is_none(),
            "default mode does not hold a TempDir guard"
        );
        std::fs::create_dir(&dest).unwrap();
        let err = resolve_clone_dest(tmp.path(), "myrepo", None, false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "got: {msg}");
        assert!(msg.contains("--into"), "error should hint at --into: {msg}");
        assert!(msg.contains("--tmp"), "error should hint at --tmp: {msg}");
    }

    #[test]
    fn into_uses_explicit_path_and_refuses_when_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("custom-name");
        let (dest, guard) = resolve_clone_dest(tmp.path(), "rupu", Some(&target), false).unwrap();
        assert_eq!(dest, target);
        assert!(guard.is_none());
        std::fs::create_dir(&target).unwrap();
        assert!(resolve_clone_dest(tmp.path(), "rupu", Some(&target), false).is_err());
    }
}

#[cfg(test)]
mod continue_restore_tests {
    use super::{continued_checkout, launch_argv, parse_launch_args, restore_launch, Args};

    fn parse(argv: &[&str]) -> Args {
        parse_launch_args(argv.iter().map(|s| s.to_string()).collect()).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn exact_registered_root_uses_own_config_layers_without_parent_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let global = base.join("home");
        let parent = base.join("parent");
        let project = parent.join("nested");
        std::fs::create_dir_all(global.join("agents")).unwrap();
        std::fs::create_dir_all(global.join("workspaces")).unwrap();
        std::fs::create_dir_all(parent.join(".rupu/transcripts")).unwrap();
        std::fs::create_dir_all(parent.join(".rupu/skills")).unwrap();
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            parent.join(".rupu/config.toml"),
            "[agent]\nmodel='parent-only'\n",
        )
        .unwrap();
        std::fs::write(
            global.join("agents/selected.md"),
            "---\nname: analyst\n---\nGlobal\n",
        )
        .unwrap();
        std::fs::write(
            global.join("workspaces/ws_selected.toml"),
            format!(
                "id='ws_selected'\npath='{}'\ncreated_at='2026-11-09T00:00:00Z'\n",
                project.display()
            ),
        )
        .unwrap();
        let binding = rupu_runtime::exact_agent::review(&global, "selected.md", "ws_selected")
            .unwrap()
            .review
            .binding;
        let proof = serde_json::to_string(&binding).unwrap();
        let exact = super::launch_project_root(&global, &project, Some(&proof)).unwrap();
        assert_eq!(exact.as_deref(), Some(project.as_path()));
        let config = crate::paths::config_paths(&global, exact.as_deref(), &project).unwrap();
        assert_eq!(config.project, Some(project.join(".rupu/config.toml")));
        assert_eq!(
            rupu_workspace::project_layer_dir(&global, exact.as_deref()),
            Some(project.join(".rupu"))
        );
        assert_eq!(
            crate::paths::transcripts_dir(&global, exact.as_deref()),
            global.join("transcripts")
        );
        assert_eq!(
            super::launch_project_root(&global, &project, None).unwrap(),
            Some(parent)
        );
        std::fs::write(
            global.join("agents/selected.md"),
            "---\nname: analyst\n---\nChanged\n",
        )
        .unwrap();
        assert!(super::launch_project_root(&global, &project, Some(&proof)).is_err());
    }

    #[test]
    fn exact_definition_proof_roundtrips_and_is_retained_by_continue() {
        let proof = r#"{"file_key":"selected.md","definition_revision":"abc"}"#;
        let original = parse(&["analyst", "--exact-agent-definition", proof]);
        let rendered = launch_argv(&original, "run_original");
        let restored = parse_launch_args(rendered).unwrap();
        assert_eq!(restored.exact_agent_definition.as_deref(), Some(proof));
        let continued = restore_launch(
            restored,
            parse(&["analyst", "--continue", "run_original", "--prompt", "next"]),
        );
        assert_eq!(continued.exact_agent_definition.as_deref(), Some(proof));
    }

    /// An original command with every kind of flag, in the order
    /// [`launch_argv`] renders them.
    const RECORDED: &[&str] = &[
        "a",
        "github:owner/repo",
        "--run-id=run_1",
        "--mode=bypass",
        "--view=full",
        "--into=/work/repo",
        "--codename=cobalt-harbor/heron#1",
        "--message-space=/spaces/run_p/messages",
        "--participant=heron#1",
        "--findings-profile=summary",
        "--skill-bundle={}",
        "--model=claude-opus-4-7",
        "--provider=anthropic",
        "--launch-depth=1",
        "--launch-ceiling=readonly",
        "--parent-run=run_p",
        "--root-run=run_r",
        "--usage-root=/runs/run_r/usage.jsonl",
        "--launch-agents=a,b",
        "--launch-workflows=",
        "--launch-actions=scm.prs.get",
        "--engagement-profile=network",
        "--engagement-profile=binary",
        "--skill=x",
        "--skill=z",
        "--preload-skill=p",
        "--no-stream",
        "--no-messaging",
        "--launch-no-messaging",
    ];

    /// The original command as launched, with its prompt.
    fn recorded() -> Args {
        parse(&[RECORDED, &["--prompt", "the original prompt"]].concat())
    }

    #[test]
    fn launch_argv_renders_every_flag_but_the_prompt() {
        assert_eq!(launch_argv(&recorded(), "run_1"), RECORDED);
    }

    #[test]
    fn launch_argv_leaves_out_a_target_that_is_the_prompt() {
        for prompt in ["fix the bug", "github: compare foo/bar"] {
            let args = parse(&["a", prompt, "--mode", "readonly"]);
            assert_eq!(
                launch_argv(&args, "run_9"),
                ["a", "--run-id=run_9", "--mode=readonly"],
                "{prompt}"
            );
        }
    }

    #[test]
    fn a_recorded_command_parses_back_to_itself() {
        let again = parse(RECORDED);
        assert_eq!(launch_argv(&again, "run_1"), RECORDED);
    }

    /// A run launched with its messaging off (a placed unit's
    /// `--no-messaging`) or narrowed (`--messaging-tool`) keeps it on a bare
    /// continue; naming either on the continue replaces the run's messaging
    /// as a whole, so the two never mix.
    #[test]
    fn a_continue_keeps_the_runs_messaging_unless_it_names_its_own() {
        let bare = |rec: &[&str]| {
            let merged = restore_launch(parse(rec), parse(&["a", "--continue", "run_1"]));
            launch_argv(&merged, "run_2")
        };
        assert_eq!(
            bare(&["a", "--no-messaging"]),
            ["a", "--run-id=run_2", "--no-messaging"]
        );
        assert_eq!(
            bare(&[
                "a",
                "--messaging-tool",
                "msg.send",
                "--messaging-tool",
                "board.post"
            ]),
            [
                "a",
                "--run-id=run_2",
                "--messaging-tool=msg.send",
                "--messaging-tool=board.post"
            ]
        );
        assert_eq!(
            bare(&["a", "--messaging-tool="]),
            ["a", "--run-id=run_2", "--messaging-tool="]
        );
        let narrowed = restore_launch(
            parse(&["a", "--no-messaging"]),
            parse(&["a", "--continue", "run_1", "--messaging-tool", "msg.send"]),
        );
        assert!(!narrowed.no_messaging);
        assert_eq!(narrowed.messaging_tools, ["msg.send"]);
        let off = restore_launch(
            parse(&["a", "--messaging-tool", "msg.send"]),
            parse(&["a", "--continue", "run_1", "--no-messaging"]),
        );
        assert!(off.no_messaging);
        assert!(off.messaging_tools.is_empty());
    }

    /// A continue's prompt is its own, never the original's (which the
    /// recorded command doesn't hold), and never displaces the recorded run
    /// target: a positional that isn't a run target is the prompt. The
    /// command the continue records holds no prompt either, so a continue of
    /// it doesn't send it again.
    #[test]
    fn a_continues_prompt_is_its_own_and_keeps_the_recorded_target() {
        for (now, prompt, flag) in [
            (
                &["a", "--continue", "run_1", "go on"][..],
                Some("go on"),
                None,
            ),
            (
                &["a", "--continue", "run_1", "go", "on"][..],
                Some("go on"),
                None,
            ),
            (
                &["a", "--continue", "run_1", "--prompt", "go on"][..],
                None,
                Some("go on"),
            ),
            (
                &["a", "--continue", "run_1", "go", "--prompt", "on"][..],
                None,
                Some("go on"),
            ),
        ] {
            let now = parse(now).prompt_words_out_of_target();
            assert!(!now.explicit.has("target"), "{now:?}");
            let merged = restore_launch(recorded(), now);
            assert_eq!(merged.target.as_deref(), Some("github:owner/repo"));
            assert_eq!(merged.prompt.as_deref(), prompt);
            assert_eq!(merged.prompt_flag.as_deref(), flag);
            assert_eq!(merged.given_prompt(), Some("go on"));
            let argv = launch_argv(&merged, "run_2");
            assert!(!argv.iter().any(|a| a.contains("go")), "{argv:?}");
            assert_eq!(&argv[..2], ["a", "github:owner/repo"]);
        }
        // A prompt that only starts like a target is the prompt: it keeps the
        // recorded target.
        let now = parse(&["a", "--continue", "run_1", "github: compare foo/bar"])
            .prompt_words_out_of_target();
        let merged = restore_launch(recorded(), now);
        assert_eq!(merged.target.as_deref(), Some("github:owner/repo"));
        assert_eq!(merged.given_prompt(), Some("github: compare foo/bar"));
        // A run target given on the continue is a target, and replaces the
        // recorded one.
        let now = parse(&["a", "--continue", "run_1", "github:o/other", "go on"])
            .prompt_words_out_of_target();
        let merged = restore_launch(recorded(), now);
        assert_eq!(merged.target.as_deref(), Some("github:o/other"));
        assert_eq!(merged.given_prompt(), Some("go on"));
        // No prompt, or a blank one: none is given.
        let bare = restore_launch(recorded(), parse(&["a", "--continue", "run_1"]));
        assert_eq!(bare.given_prompt(), None);
        let blank = restore_launch(
            recorded(),
            parse(&["a", "--continue", "run_1", "--prompt", " "]),
        );
        assert_eq!(blank.given_prompt(), None);
    }

    #[test]
    fn a_bare_continue_restores_every_flag() {
        let now = parse(&["a", "--continue", "run_1", "--run-id", "run_2"]);
        let merged = restore_launch(recorded(), now);
        let expected: Vec<&str> = RECORDED
            .iter()
            .map(|t| {
                if *t == "--run-id=run_1" {
                    "--run-id=run_2"
                } else {
                    t
                }
            })
            .collect();
        assert_eq!(launch_argv(&merged, "run_2"), expected);
        assert_eq!(merged.run_id.as_deref(), Some("run_2"));
        assert_eq!(merged.continue_from.as_deref(), Some("run_1"));
        assert_eq!(merged.prompt, None);
        assert_eq!(merged.prompt_flag, None);
    }

    #[test]
    fn a_flag_on_the_continue_replaces_only_its_own_setting() {
        let now = parse(&[
            "a",
            "--continue",
            "run_1",
            "--model",
            "claude-sonnet-4-6",
            "--skill",
            "y",
        ]);
        let merged = restore_launch(recorded(), now);
        // The skill list is replaced, not appended to; the preload stays.
        let expected: Vec<&str> = RECORDED
            .iter()
            .filter(|t| **t != "--skill=z")
            .map(|t| match *t {
                "--run-id=run_1" => "--run-id=run_2",
                "--model=claude-opus-4-7" => "--model=claude-sonnet-4-6",
                "--skill=x" => "--skill=y",
                t => t,
            })
            .collect();
        assert_eq!(launch_argv(&merged, "run_2"), expected);
    }

    #[test]
    fn every_flag_given_on_the_continue_wins() {
        let given = [
            "a",
            "github:other/repo",
            "--run-id=run_2",
            "--mode=readonly",
            "--view=focused",
            "--codename=amber-reef/lynx#2",
            "--message-space=/spaces/run_q/messages",
            "--participant=lynx#2",
            "--findings-profile=full",
            "--skill-bundle=[]",
            "--model=m2",
            "--provider=openai",
            "--launch-depth=2",
            "--launch-ceiling=ask",
            "--parent-run=run_q",
            "--root-run=run_s",
            "--launch-agents=c",
            "--launch-workflows=w",
            "--engagement-profile=web",
            "--skill=s",
            "--preload-skill=q",
            "--messaging-tool=msg.send",
            "--tmp",
        ];
        let now = parse(&[&given[..], &["--continue", "run_1"]].concat());
        let merged = restore_launch(recorded(), now);
        // A switch has no "off" spelling, so the recorded `--no-stream`
        // stays; `--launch-no-messaging` goes with the rest of the link.
        let mut expected = given.to_vec();
        expected.insert(expected.len() - 1, "--no-stream");
        assert_eq!(launch_argv(&merged, "run_2"), expected);
    }

    #[test]
    fn a_continue_reuses_the_checkout_its_original_run_cloned() {
        let cwd = tempfile::tempdir().unwrap();
        let into = cwd.path().join("elsewhere");
        let default = cwd.path().join("repo");
        // Nothing there yet: clone.
        assert_eq!(
            continued_checkout(cwd.path(), "repo", None, false, true),
            None
        );
        std::fs::create_dir(&default).unwrap();
        std::fs::create_dir(&into).unwrap();
        assert_eq!(
            continued_checkout(cwd.path(), "repo", None, false, true),
            Some(default)
        );
        assert_eq!(
            continued_checkout(cwd.path(), "repo", Some(&into), false, true),
            Some(into.clone())
        );
        // A fresh run never reuses (`resolve_clone_dest` refuses), and
        // `--tmp` clones afresh as the original did.
        assert_eq!(
            continued_checkout(cwd.path(), "repo", None, false, false),
            None
        );
        assert_eq!(
            continued_checkout(cwd.path(), "repo", Some(&into), true, true),
            None
        );
    }
}

#[cfg(test)]
mod explicit_continuation_list_tests {
    use super::*;
    fn parse(values: &[&str]) -> Args {
        parse_launch_args(values.iter().map(|v| v.to_string()).collect()).unwrap()
    }
    #[test]
    fn clear_one_list_inherits_other_lists_and_preserves_mode_and_bundle() {
        let recorded = parse(&[
            "agent",
            "--mode=readonly",
            "--skill=project:inspect",
            "--preload-skill=global:notes",
            "--engagement-profile=network",
            "--skill-bundle={}",
        ]);
        let mut selected = restore_launch(
            recorded,
            parse(&[
                "agent",
                "--continue=run_original",
                r#"--continue-options={"skills":[]}"#,
            ]),
        );
        resolve_continuation_lists(&mut selected).unwrap();
        assert!(selected.skills.is_empty());
        assert_eq!(selected.preload_skills, ["global:notes"]);
        assert_eq!(selected.engagement_profiles, ["network"]);
        assert_eq!(selected.mode.as_deref(), Some("readonly"));
        assert_eq!(selected.skill_bundle.as_deref(), Some("{}"));
        assert!(selected.continue_options.is_none());
        let saved = launch_argv(&selected, "run_next");
        assert!(!saved
            .iter()
            .any(|s| s.starts_with("--continue-options=") || s.starts_with("--continue=")));
        assert!(saved.iter().any(|s| s.starts_with("--launch-lists=")));
        let mut again = restore_launch(
            parse_launch_args(saved).unwrap(),
            parse(&["agent", "--continue=run_next"]),
        );
        resolve_continuation_lists(&mut again).unwrap();
        assert!(again.skills.is_empty());
        assert_eq!(again.preload_skills, ["global:notes"]);
        assert_eq!(again.engagement_profiles, ["network"]);
    }
    #[test]
    fn newer_cli_replacement_wins_over_recorded_resolved_marker() {
        let recorded = parse(&[
            "agent",
            r#"--launch-lists={"skills":[],"preload_skills":["notes"],"engagement_profiles":[]}"#,
        ]);
        let mut selected = restore_launch(
            recorded,
            parse(&[
                "agent",
                "--continue=run_next",
                "--skill=inspect",
                "--engagement-profile=web",
            ]),
        );
        resolve_continuation_lists(&mut selected).unwrap();
        assert_eq!(selected.skills, ["inspect"]);
        assert_eq!(selected.preload_skills, ["notes"]);
        assert_eq!(selected.engagement_profiles, ["web"]);
        let saved = launch_argv(&selected, "run_third");
        let restored = restore_launch(
            parse_launch_args(saved).unwrap(),
            parse(&["agent", "--continue=run_third"]),
        );
        assert_eq!(restored.skills, ["inspect"]);
        assert_eq!(restored.preload_skills, ["notes"]);
    }
    #[test]
    fn explicit_normalized_marker_counts_as_selected_but_command_flags_win() {
        let original = parse(&[
            "agent",
            "--skill=old",
            "--preload-skill=old-notes",
            "--engagement-profile=network",
        ]);
        let now = parse(&[
            "agent",
            "--continue=run_original",
            r#"--launch-lists={"skills":[],"preload_skills":[],"engagement_profiles":[]}"#,
            "--skill=new",
        ]);
        let mut selected = restore_launch(original, now);
        resolve_continuation_lists(&mut selected).unwrap();
        assert_eq!(selected.skills, ["new"]);
        assert!(selected.preload_skills.is_empty() && selected.engagement_profiles.is_empty());
    }

    #[test]
    fn all_clear_and_later_partial_replacement_do_not_revive_old_values() {
        let recorded = parse(&[
            "agent",
            "--skill=old",
            "--preload-skill=notes",
            "--engagement-profile=network",
        ]);
        let mut selected = restore_launch(
            recorded,
            parse(&[
                "agent",
                "--continue=run_original",
                r#"--continue-options={"skills":[],"preload_skills":[],"engagement_profiles":[]}"#,
            ]),
        );
        resolve_continuation_lists(&mut selected).unwrap();
        let saved = launch_argv(&selected, "run_next");
        let mut again = restore_launch(
            parse_launch_args(saved).unwrap(),
            parse(&[
                "agent",
                "--continue=run_next",
                r#"--continue-options={"preload_skills":["new"]}"#,
            ]),
        );
        resolve_continuation_lists(&mut again).unwrap();
        assert!(again.skills.is_empty());
        assert_eq!(again.preload_skills, ["new"]);
        assert!(again.engagement_profiles.is_empty());
    }
    #[test]
    fn old_transcript_carry_is_resolved_before_independent_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("old.jsonl");
        let event = rupu_transcript::Event::RunStart {
            run_id: "run_original".into(),
            workspace_id: "ws_test".into(),
            agent: "agent".into(),
            provider: "mock".into(),
            model: "mock".into(),
            started_at: chrono::Utc::now(),
            mode: rupu_transcript::RunMode::Readonly,
            schema: None,
            system_prompt: None,
            codename: None,
            customer: None,
            launch_skills: vec!["inspect".into()],
            launch_preload_skills: vec!["notes".into()],
            launch_args: vec![],
        };
        std::fs::write(&path, serde_json::to_string(&event).unwrap() + "\n").unwrap();
        for (raw, expected_skills, expected_preload) in [
            (r#"--continue-options={"skills":[]}"#, vec![], vec!["notes"]),
            (
                r#"--continue-options={"preload_skills":[]}"#,
                vec!["inspect"],
                vec![],
            ),
            (
                r#"--continue-options={"skills":["replacement"]}"#,
                vec!["replacement"],
                vec!["notes"],
            ),
        ] {
            let mut args = parse(&["agent", "--continue=run_original", raw]);
            assert!(carry_unrecorded(tmp.path(), "run_original", &path, &mut args).unwrap());
            resolve_continuation_lists(&mut args).unwrap();
            assert_eq!(args.skills, expected_skills);
            assert_eq!(args.preload_skills, expected_preload);
        }
        for (raw, expected_skills, expected_preload) in [
            (r#"--launch-lists={"skills":[]}"#, vec![], vec!["notes"]),
            (
                r#"--launch-lists={"preload_skills":[]}"#,
                vec!["inspect"],
                vec![],
            ),
            (
                r#"--launch-lists={"skills":["replacement"]}"#,
                vec!["replacement"],
                vec!["notes"],
            ),
            (
                r#"--launch-lists={"skills":[],"preload_skills":[],"engagement_profiles":[]}"#,
                vec![],
                vec![],
            ),
        ] {
            let mut args = parse(&["agent", "--continue=run_original", raw]);
            hydrate_launch_lists(&mut args);
            carry_unrecorded(tmp.path(), "run_original", &path, &mut args).unwrap();
            resolve_continuation_lists(&mut args).unwrap();
            assert_eq!(args.skills, expected_skills);
            assert_eq!(args.preload_skills, expected_preload);
        }
    }
    #[test]
    fn explicit_request_flag_rejects_legacy_list_conflicts_and_fresh_launch() {
        for values in [
            vec!["agent", r#"--continue-options={"skills":[]}"#],
            vec![
                "agent",
                "--continue=run_original",
                "--skill=inspect",
                r#"--continue-options={"skills":[]}"#,
            ],
            vec![
                "agent",
                "--continue=run_original",
                "--preload-skill=notes",
                r#"--continue-options={"skills":[]}"#,
            ],
            vec![
                "agent",
                "--continue=run_original",
                "--engagement-profile=code",
                r#"--continue-options={"skills":[]}"#,
            ],
        ] {
            assert!(parse_launch_args(values.into_iter().map(str::to_string).collect()).is_err());
        }
        // The preexisting continuation path records no new normalized marker.
        let mut legacy = restore_launch(
            parse(&["agent", "--skill=old"]),
            parse(&["agent", "--continue=run_original"]),
        );
        resolve_continuation_lists(&mut legacy).unwrap();
        assert_eq!(legacy.skills, ["old"]);
        assert!(legacy.launch_lists.is_none());
    }
}

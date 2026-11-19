//! W6 §6 test 1: every `RunArgv` a launcher renders parses with the real
//! clap `Cli` back into the same `RunArgv`. `rupu_runtime::argv` and the
//! CLI's flag definitions cannot drift apart: a renamed, dropped or
//! re-typed flag fails here, not on a detached child nobody watches.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

use clap::Parser as _;
use rupu_cli::cmd::{self, run::RunAction};
use rupu_cli::{Cli, Cmd};
use rupu_coverage::FindingProfile;
use rupu_providers::types::CyberAccessProgram;
use rupu_runtime::argv::{
    AgentRun, AgentiflowRun, AutoflowRun, FlowAttach, LaunchLink, LaunchMessaging, MessageSpace,
    RunArgv, SessionCompact, SessionSend, SessionStart, SessionWorker, WorkflowControl,
    WorkflowRef, WorkflowRun,
};
use rupu_tools::PermissionMode;

/// Prompts that break naive renderings: a leading `-`, a bare `--`, newlines,
/// both quote kinds, shell metacharacters, an `=` and trailing whitespace.
const PROMPTS: &[&str] = &[
    "look at PR",
    "- enumerate the hosts",
    "--help",
    "-x",
    "line one\nline \"two\"\n'three'",
    "$HOME `id` ; rm -rf / && echo |",
    "k=v --prompt=again ",
];

const MODES: [Option<PermissionMode>; 4] = [
    None,
    Some(PermissionMode::Ask),
    Some(PermissionMode::Bypass),
    Some(PermissionMode::Readonly),
];

fn flow() -> FlowAttach {
    FlowAttach {
        run_dir: PathBuf::from("/g/agentiflows/af_01X with space"),
        participant: "recon#1".into(),
    }
}

/// A flow's space and another run's, both of which `rupu run` joins.
fn spaces() -> [MessageSpace; 2] {
    [
        MessageSpace {
            dir: PathBuf::from("/g/agentiflows/af_01X with space"),
            participant: "recon#1".into(),
        },
        MessageSpace {
            dir: PathBuf::from("/g/runs/run_01P/messages"),
            participant: "lynx>otter#1".into(),
        },
    ]
}

/// The links a launcher renders: every cap empty, full, and the optional
/// parts present and absent.
fn links() -> Vec<LaunchLink> {
    let base = LaunchLink {
        depth: 3,
        ceiling: PermissionMode::Readonly,
        parent_run: "run_01PARENT".into(),
        root_run: "run_01ROOT".into(),
        usage_root: Some(PathBuf::from("/g/runs/run 01ROOT/usage.jsonl")),
        agents: vec!["recon".into(), "exploit".into()],
        workflows: vec!["sweep".into()],
        actions: Some(vec!["issues.get".into()]),
        no_messaging: false,
        strict_approval: false,
    };
    vec![
        base.clone(),
        LaunchLink {
            no_messaging: true,
            strict_approval: true,
            ..base.clone()
        },
        LaunchLink {
            depth: 1,
            ceiling: PermissionMode::Bypass,
            usage_root: None,
            agents: vec![],
            workflows: vec![],
            actions: None,
            ..base.clone()
        },
        LaunchLink {
            ceiling: PermissionMode::Ask,
            actions: Some(vec![]),
            ..base
        },
    ]
}

fn agent_runs() -> Vec<RunArgv> {
    let mut out = Vec::new();
    // Every combination of the optional parts, each prompt in turn.
    for mask in 0u32..(1 << 11) {
        let on = |bit: u32| mask & (1 << bit) != 0;
        let mut r = AgentRun::new("recon", "run_01ROUNDTRIP");
        if on(0) {
            r.target = Some("github:o/r#42".into());
            r.tmp_clone = true;
        }
        if on(1) {
            r.codename = Some("cobalt-harbor/heron#412".into());
        }
        r.mode = MODES[(mask as usize >> 2) % MODES.len()];
        if on(4) {
            r.findings_profile = Some(if on(0) {
                FindingProfile::Full
            } else {
                FindingProfile::Summary
            });
        }
        if on(5) {
            r.engagement_profiles = vec!["network".into(), "web".into()];
        }
        if on(6) {
            r.message_space = Some(spaces()[mask as usize % 2].clone());
        }
        if on(7) {
            r.skills = vec!["pdf".into(), "project:notes".into()];
            r.preload_skills = vec!["house-style".into()];
        }
        if on(8) {
            r.skill_bundle = Some(format!(
                r#"{{"version":1,"skills":[{{"layer":"global","name":"pdf","content_hash":"{}"}}]}}"#,
                "a".repeat(64)
            ));
        }
        r.cyber = match mask % 4 {
            1 => Some(CyberAccessProgram::Standard),
            2 => Some(CyberAccessProgram::DaybreakBlue),
            3 => Some(CyberAccessProgram::DaybreakRed),
            _ => None,
        };
        r.messaging = messagings()[(mask as usize >> 9) % 4].clone();
        r.prompt = match mask as usize % (PROMPTS.len() + 1) {
            0 => None,
            i => Some(PROMPTS[i - 1].to_string()),
        };
        out.push(RunArgv::Agent(r));
    }
    // A clone without a target is the caller's choice too.
    let mut tmp_only = AgentRun::new("recon", "run_01ROUNDTRIP");
    tmp_only.tmp_clone = true;
    out.push(RunArgv::Agent(tmp_only));
    // A launched child, alone and alongside a flow.
    for (i, link) in links().into_iter().enumerate() {
        let mut r = AgentRun::new("recon", "run_01ROUNDTRIP");
        r.codename = Some("cobalt-harbor/heron>lynx#1".into());
        r.prompt = Some(PROMPTS[i % PROMPTS.len()].into());
        r.message_space = (i % 2 == 0).then(|| spaces()[i % 4 / 2].clone());
        r.launch = Some(link);
        out.push(RunArgv::Agent(r));
    }
    // A launched child continued from its interrupted run: no prompt.
    for link in links() {
        let mut r = AgentRun::new("recon", "run_01ROUNDTRIPNEXT");
        r.codename = Some("cobalt-harbor/heron>lynx#1".into());
        r.mode = Some(PermissionMode::Bypass);
        r.continue_from = Some("run_01ROUNDTRIP".into());
        r.launch = Some(link);
        out.push(RunArgv::Agent(r));
    }
    // A CP continue, overriding the model and/or provider the original
    // run was launched with; and a fresh launch on another model.
    for (model, provider) in [
        (Some("claude-opus-5-5"), None),
        (None, Some("openai")),
        (Some("-dash-model"), Some("anthropic")),
    ] {
        for continued in [false, true] {
            let mut r = AgentRun::new("recon", "run_01ROUNDTRIPNEXT");
            r.continue_from = continued.then(|| "sub_01ROUNDTRIP".into());
            r.prompt = (!continued).then(|| "go".into());
            r.model = model.map(str::to_string);
            r.provider = provider.map(str::to_string);
            out.push(RunArgv::Agent(r));
        }
    }
    // A continue given a prompt (the CP's optional `prompt`), alone, on
    // another model, and as a launched child: every prompt shape travels
    // as ONE `--prompt=` element next to `--continue`.
    for (i, prompt) in PROMPTS.iter().enumerate() {
        let mut r = AgentRun::new("recon", "run_01ROUNDTRIPNEXT");
        r.continue_from = Some(if i % 2 == 0 {
            "run_01ROUNDTRIP".into()
        } else {
            "sub_01ROUNDTRIP".into()
        });
        r.prompt = Some(prompt.to_string());
        r.model = (i % 3 == 1).then(|| "claude-opus-5-5".into());
        r.provider = (i % 3 == 2).then(|| "openai".into());
        r.mode = MODES[i % MODES.len()];
        out.push(RunArgv::Agent(r));
    }
    for (i, link) in links().into_iter().enumerate() {
        let mut r = AgentRun::new("recon", "run_01ROUNDTRIPNEXT");
        r.continue_from = Some("run_01ROUNDTRIP".into());
        r.prompt = Some(PROMPTS[i % PROMPTS.len()].into());
        r.launch = Some(link);
        out.push(RunArgv::Agent(r));
    }
    // Explicit clears and replacements travel as one typed JSON argument.
    for raw in [
        r#"{"skills":[]}"#,
        r#"{"preload_skills":[],"engagement_profiles":[]}"#,
        r#"{"skills":["project:inspect"],"preload_skills":[]}"#,
    ] {
        let mut r = AgentRun::new("recon", "run_01ROUNDTRIPNEXT");
        r.continue_from = Some("run_01ROUNDTRIP".into());
        r.continue_options = Some(
            rupu_runtime::continuation_options::ContinuationListOverrides::decode(raw).unwrap(),
        );
        out.push(RunArgv::Agent(r));
    }
    // A placed unit continued with its workflow's messaging still set.
    for messaging in messagings() {
        let mut r = AgentRun::new("recon", "run_01ROUNDTRIPNEXT");
        r.continue_from = Some("run_01ROUNDTRIP".into());
        r.messaging = messaging;
        out.push(RunArgv::Agent(r));
    }
    out
}

/// A placed unit's workflow `messaging:` switch: the default, off, a
/// narrowed list (an alias kept as given) and an empty one.
fn messagings() -> [LaunchMessaging; 4] {
    [
        LaunchMessaging::Default,
        LaunchMessaging::Off,
        LaunchMessaging::Tools(vec!["msg.send".into(), "board.post".into()]),
        LaunchMessaging::Tools(Vec::new()),
    ]
}

fn workflow_runs() -> Vec<RunArgv> {
    let mut out = Vec::new();
    for mask in 0u32..(1 << 7) {
        let on = |bit: u32| mask & (1 << bit) != 0;
        let file = on(0);
        let mut r = WorkflowRun::new(
            if file {
                WorkflowRef::File(PathBuf::from("/runs/x/generated/gen abc.yaml"))
            } else {
                WorkflowRef::Name("web-assess".into())
            },
            "run_01ROUNDTRIP",
        );
        // clap refuses `--file` together with a target.
        if on(1) && !file {
            r.target = Some("github:o/r".into());
        }
        r.mode = MODES[(mask as usize >> 2) % MODES.len()];
        r.plain = on(4);
        if on(5) {
            r.inputs = BTreeMap::from([
                ("depth".to_string(), "a=b c".to_string()),
                ("target".to_string(), "-x 'y'".to_string()),
            ]);
            r.engagement_profiles = vec!["web".into()];
        }
        if on(6) {
            r.flow = Some(flow());
        }
        out.push(RunArgv::Workflow(r));
    }
    for link in links() {
        let mut r = WorkflowRun::new(WorkflowRef::Name("web-assess".into()), "run_01ROUNDTRIP");
        r.plain = true;
        r.codename = Some("cobalt-harbor/heron>sweep#1".into());
        r.launch = Some(link);
        out.push(RunArgv::Workflow(r));
    }
    // A named workflow child runs the file its parent vetted, under the
    // catalog id it was vetted as.
    let mut r = WorkflowRun::new(
        WorkflowRef::File(PathBuf::from("/home/.rupu/workflows/sweep.yaml")),
        "run_01ROUNDTRIP",
    );
    r.workflow_name = Some("sweep".into());
    r.launch = links().pop();
    out.push(RunArgv::Workflow(r));
    out
}

fn controls() -> Vec<RunArgv> {
    let mut out = Vec::new();
    for mode in MODES {
        for gate in [None, Some("gate_b".to_string())] {
            for approver in [None, Some("web".to_string())] {
                out.push(RunArgv::WorkflowControl(WorkflowControl::Approve {
                    run_id: "run_x".into(),
                    mode,
                    gate: gate.clone(),
                    approver,
                }));
            }
            for reason in [None, Some("-not now\nsorry".to_string())] {
                out.push(RunArgv::WorkflowControl(WorkflowControl::Reject {
                    run_id: "run_x".into(),
                    reason,
                    gate: gate.clone(),
                }));
            }
        }
        for if_unfinished in [false, true] {
            for restart_interrupted in [false, true] {
                out.push(RunArgv::WorkflowControl(WorkflowControl::Resume {
                    run_id: "run_x".into(),
                    mode,
                    if_unfinished,
                    restart_interrupted,
                }));
            }
        }
    }
    out
}

/// Skill entries a session's argv carries, the first `n` of them.
fn skills(n: usize) -> Vec<String> {
    ["pdf", "project:notes"][..n]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn sessions() -> Vec<RunArgv> {
    let mut out = Vec::new();
    for mask in 0u32..(1 << 6) {
        let on = |bit: u32| mask & (1 << bit) != 0;
        let target = on(0).then(|| "github:o/r".to_string());
        out.push(RunArgv::SessionStart(SessionStart {
            project_notes: None,
            tool_ceiling: None,
            mcp_tools: None,
            mcp_catalog_revision: None,
            effort: None,
            skill_preset: None,
            tools: None,
            agent: "triage".into(),
            provider: on(4).then(|| "named-account".into()),
            model: on(4).then(|| "deliberate-model".into()),
            workspace_id: on(5).then(|| "ws_selected".into()),
            idle: false,
            into: target
                .as_ref()
                .filter(|_| on(1))
                .map(|_| PathBuf::from("/clones/x y")),
            target,
            mode: MODES[mask as usize % MODES.len()],
            prompt: on(2).then(|| PROMPTS[mask as usize % PROMPTS.len()].to_string()),
            detach: on(3),
            skills: skills(if on(4) { 2 } else { 0 }),
            preload_skills: skills(if on(5) { 1 } else { 0 }),
        }));
    }
    out.push(RunArgv::SessionStart(SessionStart {
        project_notes: None,
        tool_ceiling: None,
        mcp_tools: None,
        mcp_catalog_revision: None,
        effort: Some("high".into()),
        skill_preset: Some("none".into()),
        tools: None,
        agent: "rupu-session".into(),
        provider: Some("openai".into()),
        model: Some("selected-model".into()),
        workspace_id: Some("ws_selected".into()),
        idle: true,
        target: None,
        mode: Some(rupu_tools::PermissionMode::Readonly),
        prompt: None,
        into: None,
        detach: true,
        skills: Vec::new(),
        preload_skills: Vec::new(),
    }));
    // Exercise absent, explicit empty, and exact/wildcard tool grants against
    // the real Clap parser, including combinations with idle and skill flags.
    let tool_cases = [
        Some(Vec::new()),
        Some(vec!["read_file".into(), "scm.*".into()]),
        Some(vec!["*".into()]),
    ];
    let starts = out.clone();
    for start in starts {
        if let RunArgv::SessionStart(start) = start {
            for tools in &tool_cases {
                let mut selected = start.clone();
                selected.tools = tools.clone();
                out.push(RunArgv::SessionStart(selected));
            }
        }
    }
    // MCP is separate from builtin grants: preserve empty and exact identities,
    // including remote names that contain punctuation/spaces.
    if let RunArgv::SessionStart(base) = out[0].clone() {
        for tools in [
            vec![],
            vec![rupu_runtime::session_mcp::ToolRef {
                server: "fixture".into(),
                tool: "search.records / exact".into(),
            }],
        ] {
            let mut selected = base.clone();
            selected.provider = Some("openai".into());
            selected.model = Some("gpt-6.1-sol".into());
            selected.effort = Some("high".into());
            selected.tools = Some(vec![]);
            selected.skill_preset = Some("none".into());
            selected.mcp_catalog_revision = (!tools.is_empty()).then(|| "opaque-revision".into());
            selected.mcp_tools = Some(tools);
            out.push(RunArgv::SessionStart(selected));
        }
    }
    if let RunArgv::SessionStart(base) = out[0].clone() {
        for ceiling in [vec![], vec!["skills.load".into()]] {
            let mut selected = base.clone();
            selected.tool_ceiling = Some(ceiling);
            out.push(RunArgv::SessionStart(selected));
        }
    }
    if let RunArgv::SessionStart(mut selected) = out[0].clone() {
        selected.agent = "rupu-session".into();
        selected.workspace_id = Some("ws_selected".into());
        selected.project_notes = Some(rupu_runtime::session_notes::ProjectNotesInput {
            project_id: "ws_selected".into(),
            notes: vec![rupu_runtime::session_notes::ProjectNoteRef {
                note_id: "note_selected".into(),
                expected_revision: 7,
            }],
        });
        out.push(RunArgv::SessionStart(selected));
    }
    let skill_sets = [skills(0), skills(1), skills(2)];
    for prompt in PROMPTS {
        for detach in [false, true] {
            for skills in &skill_sets {
                out.push(RunArgv::SessionSend(SessionSend {
                    project_notes: None,
                    session_id: "ses_01X".into(),
                    prompt: Some(prompt.to_string()),
                    detach,
                    skills: skills.clone(),
                }));
            }
        }
    }
    for skills in &skill_sets[1..] {
        out.push(RunArgv::SessionSend(SessionSend {
            project_notes: None,
            session_id: "ses_01X".into(),
            prompt: None,
            detach: true,
            skills: skills.clone(),
        }));
    }
    out.push(RunArgv::SessionSend(SessionSend {
        session_id: "ses_01X".into(),
        prompt: Some("--quoted prompt".into()),
        detach: true,
        skills: vec![],
        project_notes: Some(rupu_runtime::session_notes::ProjectNotesInput {
            project_id: "ws_one".into(),
            notes: vec![rupu_runtime::session_notes::ProjectNoteRef {
                note_id: "note_one".into(),
                expected_revision: 7,
            }],
        }),
    }));
    out.push(RunArgv::SessionWorker(SessionWorker {
        approval_channel: false,
        session_id: "ses_01X".into(),
    }));
    for (session_id, window, compaction_id) in [
        ("ses_01X", None, None),
        ("-ses", Some(1_000_000), Some("cmp_01X")),
    ] {
        out.push(RunArgv::SessionCompact(SessionCompact {
            session_id: session_id.into(),
            window,
            compaction_id: compaction_id.map(str::to_string),
        }));
    }
    out
}

fn agentiflows() -> Vec<RunArgv> {
    ["acme", "-x"]
        .into_iter()
        .flat_map(|def| {
            [false, true].map(|global_definition_only| {
                RunArgv::Agentiflow(AgentiflowRun {
                    definition: def.into(),
                    run_id: "af_01X".into(),
                    global_definition_only,
                })
            })
        })
        .collect()
}

fn autoflow_runs() -> Vec<RunArgv> {
    let mut out = Vec::new();
    for name in ["fix-issues", "-x"] {
        for repo in [None, Some("github:acme/widgets".to_string())] {
            for mode in [
                None,
                Some(PermissionMode::Bypass),
                Some(PermissionMode::Readonly),
            ] {
                out.push(RunArgv::AutoflowRun(AutoflowRun {
                    source_pin: None,
                    name: name.into(),
                    target: "github:acme/widgets/issues/42".into(),
                    repo: repo.clone(),
                    mode,
                }));
            }
        }
    }
    if let Some(RunArgv::AutoflowRun(mut pinned)) = out.first().cloned() {
        pinned.source_pin = Some(r#"{"path":"/selected/source.yaml","scope":"project"}"#.into());
        out.push(RunArgv::AutoflowRun(pinned));
    }
    out
}

fn mode(word: Option<String>) -> Option<PermissionMode> {
    word.map(|w| PermissionMode::parse(&w).expect("a mode word clap accepted"))
}

fn flow_of(run_dir: Option<PathBuf>, participant: Option<String>) -> Option<FlowAttach> {
    match (run_dir, participant) {
        (Some(run_dir), Some(participant)) => Some(FlowAttach {
            run_dir,
            participant,
        }),
        (None, None) => None,
        other => panic!("clap let half a fleet pair through: {other:?}"),
    }
}

/// The `RunArgv` a parsed command line stands for: the inverse of
/// `RunArgv::to_args`.
fn back(cli: Cli) -> RunArgv {
    match cli.command {
        Cmd::Run { argv } => {
            let RunAction::Launch(argv) = cmd::run::classify(argv).unwrap() else {
                panic!("an agent run classified as a run control action");
            };
            let a = cmd::run::parse_launch_args(argv).unwrap();
            assert_eq!(a.prompt, None, "the prompt is never positional");
            let messaging = a.messaging();
            RunArgv::Agent(AgentRun {
                agent: a.agent,
                exact_agent_definition: a.exact_agent_definition,
                target: a.target,
                run_id: a.run_id.expect("every agent run carries its id"),
                codename: a.codename.map(|c| c.to_string()),
                codename_env: false,
                mode: mode(a.mode),
                prompt: a.prompt_flag,
                findings_profile: a.findings_profile,
                cyber: a.cyber,
                engagement_profiles: a.engagement_profiles,
                skills: a.skills,
                preload_skills: a.preload_skills,
                skill_bundle: a.skill_bundle,
                tmp_clone: a.tmp,
                messaging,
                message_space: flow_of(a.message_space, a.participant).map(|f| MessageSpace {
                    dir: f.run_dir,
                    participant: f.participant,
                }),
                continue_from: a.continue_from,
                continue_options: a.continue_options,
                model: a.model,
                provider: a.provider,
                launch: a.launch.link(),
            })
        }
        Cmd::Workflow { action } => match action {
            cmd::workflow::Action::Run {
                name,
                target,
                input,
                mode: m,
                plain,
                run_id,
                engagement_profiles,
                fleet_run_dir,
                fleet_participant,
                file,
                workflow_name,
                codename,
                launch,
                ..
            } => RunArgv::Workflow(WorkflowRun {
                workflow: match (name, file) {
                    (Some(name), None) => WorkflowRef::Name(name),
                    (None, Some(file)) => WorkflowRef::File(file),
                    other => panic!("clap let a name AND a file through: {other:?}"),
                },
                workflow_name: workflow_name.map(|n| *n),
                target,
                run_id: run_id.expect("every workflow run carries its id"),
                mode: mode(m),
                inputs: input.into_iter().collect(),
                plain,
                engagement_profiles,
                flow: flow_of(fleet_run_dir, fleet_participant),
                codename: codename.map(|c| c.to_string()),
                launch: launch.link(),
            }),
            cmd::workflow::Action::Approve {
                run_id,
                mode: m,
                gate,
                approver,
            } => RunArgv::WorkflowControl(WorkflowControl::Approve {
                run_id,
                mode: mode(m),
                gate,
                approver,
            }),
            cmd::workflow::Action::Reject {
                run_id,
                reason,
                gate,
            } => RunArgv::WorkflowControl(WorkflowControl::Reject {
                run_id,
                reason,
                gate,
            }),
            cmd::workflow::Action::Resume {
                run_id,
                mode: m,
                plain,
                if_unfinished,
                restart_interrupted,
            } => {
                assert!(!plain, "never rendered");
                RunArgv::WorkflowControl(WorkflowControl::Resume {
                    run_id,
                    mode: mode(m),
                    if_unfinished,
                    restart_interrupted,
                })
            }
            other => panic!("not a rendered workflow command: {other:?}"),
        },
        Cmd::Session { action } => match action {
            cmd::session::Action::Start(s) => {
                assert_eq!(s.prompt, None, "the prompt is never positional");
                RunArgv::SessionStart(SessionStart {
                    project_notes: s.project_notes,
                    tool_ceiling: s
                        .tool_ceiling
                        .as_deref()
                        .map(|raw| serde_json::from_str(raw).unwrap()),
                    mcp_tools: s
                        .mcp_tools
                        .as_deref()
                        .map(|v| serde_json::from_str(v).unwrap()),
                    mcp_catalog_revision: s.mcp_catalog_revision,
                    tools: if s.no_tools || !s.tools.is_empty() {
                        Some(s.tools)
                    } else {
                        None
                    },
                    effort: s.effort,
                    skill_preset: s.skill_preset,
                    agent: s.agent,
                    provider: s.provider,
                    model: s.model,
                    workspace_id: s.workspace_id,
                    idle: s.idle,
                    target: s.target,
                    mode: mode(s.mode),
                    prompt: s.prompt_flag,
                    into: s.into,
                    detach: s.detach,
                    skills: s.skills,
                    preload_skills: s.preload_skills,
                })
            }
            cmd::session::Action::Send(s) => RunArgv::SessionSend(SessionSend {
                project_notes: s.project_notes,
                session_id: s.session_id,
                prompt: s.prompt,
                detach: s.detach,
                skills: s.skills,
            }),
            cmd::session::Action::RunWorker(w) => RunArgv::SessionWorker(SessionWorker {
                approval_channel: w.approval_channel,
                session_id: w.session_id,
            }),
            cmd::session::Action::Compact {
                session_id,
                window,
                compaction_id,
            } => RunArgv::SessionCompact(SessionCompact {
                session_id,
                window,
                compaction_id,
            }),
            other => panic!("not a rendered session command: {other:?}"),
        },
        Cmd::Agentiflow {
            action:
                cmd::agentiflow::Action::Run {
                    def,
                    detach,
                    run_id,
                    global_definition_only,
                },
        } => {
            assert!(!detach, "the detached child must not detach again");
            RunArgv::Agentiflow(AgentiflowRun {
                definition: def,
                run_id: run_id.expect("the detached child carries its id"),
                global_definition_only,
            })
        }
        Cmd::Autoflow {
            action:
                cmd::autoflow::Action::Run {
                    name,
                    target,
                    repo,
                    mode: m,
                    source_pin,
                },
        } => RunArgv::AutoflowRun(AutoflowRun {
            source_pin,
            name,
            target,
            repo,
            mode: mode(m),
        }),
        other => panic!("not a rendered command: {other:?}"),
    }
}

#[test]
fn argv_roundtrip() {
    let all: Vec<RunArgv> = [
        agent_runs(),
        workflow_runs(),
        controls(),
        sessions(),
        agentiflows(),
        autoflow_runs(),
    ]
    .concat();
    assert!(all.len() > 300, "the generated set shrank: {}", all.len());
    for argv in all {
        let full: Vec<OsString> = std::iter::once(OsString::from("rupu"))
            .chain(argv.to_args())
            .collect();
        let cli =
            Cli::try_parse_from(&full).unwrap_or_else(|e| panic!("clap rejected {full:?}:\n{e}"));
        assert_eq!(back(cli), argv, "{full:?}");
    }
}

/// The legacy env form an old SSH remote gets keeps every other flag: only
/// `--codename` moves (to `RUPU_CODENAME`, which `rupu run` still reads).
#[test]
fn the_env_form_drops_only_the_codename_flag() {
    use rupu_runtime::argv::FeatureSet;
    for argv in agent_runs() {
        let (legacy, _) = argv.for_peer(&FeatureSet::shell_peer(Vec::<String>::new()));
        let full: Vec<OsString> = std::iter::once(OsString::from("rupu"))
            .chain(legacy.to_args())
            .collect();
        let RunArgv::Agent(mut want) = argv else {
            unreachable!()
        };
        let RunArgv::Agent(got) = back(Cli::try_parse_from(&full).unwrap()) else {
            unreachable!()
        };
        assert_eq!(got.codename, None, "{full:?}");
        want.codename = None;
        assert_eq!(got, want, "{full:?}");
    }
}

/// A placed unit's workflow `messaging:` switch on `rupu run`: off is the
/// bare `--no-messaging`, tools one `--messaging-tool <name>` each, the
/// default no flag; clap reads each back.
#[test]
fn messaging_flags_render_and_parse_back() {
    let parsed = |argv: &RunArgv| {
        let full: Vec<OsString> = std::iter::once(OsString::from("rupu"))
            .chain(argv.to_args())
            .collect();
        let Cmd::Run { argv } = Cli::try_parse_from(&full).unwrap().command else {
            panic!("not a run: {full:?}");
        };
        let RunAction::Launch(argv) = cmd::run::classify(argv).unwrap() else {
            panic!("not a launch: {full:?}");
        };
        cmd::run::parse_launch_args(argv).unwrap()
    };
    let run = |m: LaunchMessaging| {
        let mut r = AgentRun::new("recon", "run_01X");
        r.messaging = m;
        RunArgv::Agent(r)
    };
    let off = run(LaunchMessaging::Off);
    assert_eq!(
        off.to_args(),
        ["run", "recon", "--run-id", "run_01X", "--no-messaging"].map(OsString::from)
    );
    let a = parsed(&off);
    assert!(a.no_messaging);
    assert_eq!(a.messaging(), LaunchMessaging::Off);

    let tools = run(LaunchMessaging::Tools(vec!["msg.send".into()]));
    assert_eq!(
        tools.to_args(),
        [
            "run",
            "recon",
            "--run-id",
            "run_01X",
            "--messaging-tool",
            "msg.send"
        ]
        .map(OsString::from)
    );
    let a = parsed(&tools);
    assert_eq!(a.messaging_tools, ["msg.send"]);
    assert_eq!(
        a.messaging().resolve().unwrap(),
        rupu_tools::MessagingSwitch::Tools(vec!["msg.send"])
    );

    let none = run(LaunchMessaging::Tools(Vec::new()));
    assert_eq!(
        parsed(&none).messaging().resolve().unwrap(),
        rupu_tools::MessagingSwitch::Tools(Vec::new())
    );

    let default = run(LaunchMessaging::Default);
    assert_eq!(
        default.to_args(),
        ["run", "recon", "--run-id", "run_01X"].map(OsString::from)
    );
    let a = parsed(&default);
    assert!(!a.no_messaging && a.messaging_tools.is_empty());
    assert_eq!(a.messaging(), LaunchMessaging::Default);
}

/// `--no-messaging` and `--messaging-tool` can't be given together, and a
/// tool that isn't a messaging tool is a usage error before the run starts.
#[test]
fn messaging_flags_conflict_and_names_are_checked() {
    let launch = |extra: &[&str]| {
        let argv: Vec<String> = ["recon"]
            .iter()
            .chain(extra)
            .map(ToString::to_string)
            .collect();
        cmd::run::parse_launch_args(argv)
    };
    let err = launch(&["--no-messaging", "--messaging-tool", "msg.send"]).unwrap_err();
    assert_eq!(
        err.kind(),
        clap::error::ErrorKind::ArgumentConflict,
        "{err}"
    );
    for bad in ["read_file", "*", "nonesuch"] {
        let err = launch(&["--messaging-tool", bad]).unwrap_err();
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ValueValidation,
            "{bad}: {err}"
        );
    }
    let alias = launch(&["--messaging-tool", "board.*"]).unwrap();
    assert_eq!(alias.messaging_tools, ["board.*"]);
}

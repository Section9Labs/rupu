//! Project notes CLI: explicit registered owner, shared domain, no model call.
use crate::output::{
    formats::{self, OutputFormat},
    report,
};
use clap::{Args as ClapArgs, Subcommand};
use rupu_project_notes::{
    CreateNote, ImportNote, ImportPreview, ListNotes, NoteHistoryPage, NotePage, NoteRecord,
    ProjectNotesStore, UpdateNote,
};
use std::{path::Path, process::ExitCode};

#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Exact registered workspace ID on this Rupu instance (ws_...).
    #[arg(long)]
    pub project: String,
    #[command(subcommand)]
    pub action: Action,
}
#[derive(Subcommand, Debug)]
pub enum Action {
    /// Browse a bounded page of shared project notes.
    List {
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[arg(long)]
        archived: bool,
        #[arg(long)]
        query: Option<String>,
    },
    /// Read a note; optionally select a retained revision.
    Show {
        note_id: String,
        #[arg(long)]
        revision: Option<u64>,
        #[arg(long)]
        expected_project_binding: Option<String>,
    },
    /// Read retained revision summaries.
    History {
        note_id: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Create a note. Retain note_id for readback after uncertain delivery.
    Create {
        note_id: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        content: String,
    },
    /// Review exact source bytes, digest and project binding without importing.
    PreviewImport { path: String },
    /// Import reviewed bytes under .rupu/memory without modifying the source.
    Import {
        note_id: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        expected_sha256: String,
        #[arg(long)]
        expected_project_binding: String,
    },
    /// Save only if the current revision still matches.
    Update {
        note_id: String,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long)]
        title: String,
        #[arg(long)]
        content: String,
    },
    /// Hide a note while retaining its full history.
    Archive {
        note_id: String,
        #[arg(long)]
        expected_revision: u64,
    },
    /// Restore an archived note with its identity and history intact.
    Restore {
        note_id: String,
        #[arg(long)]
        expected_revision: u64,
    },
}

pub fn ensure_output_format(format: OutputFormat) -> anyhow::Result<()> {
    formats::ensure_supported("project-notes", format, report::TABLE_JSON)
}
pub async fn handle(args: Args, format: Option<OutputFormat>) -> ExitCode {
    let selected = format.unwrap_or(OutputFormat::Table);
    let result = (|| {
        // Fail before all writes if output format is unsupported.
        ensure_output_format(selected)?;
        let global = crate::paths::global_dir()?;
        execute(&global, args)?.print(selected)
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => crate::output::diag::fail(e),
    }
}
fn execute(global: &Path, args: Args) -> anyhow::Result<Output> {
    let registry = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    };
    let workspace = registry
        .load(&args.project)?
        .ok_or_else(|| anyhow::anyhow!("Registered project not found on this instance"))?;
    anyhow::ensure!(
        workspace.id == args.project,
        "Registered project identity changed"
    );
    let store = ProjectNotesStore::new(global, &workspace.id, Path::new(&workspace.path))?;
    let result = match args.action {
        Action::List {
            offset,
            limit,
            archived,
            query,
        } => Output::Page(store.list(ListNotes {
            offset,
            limit,
            include_archived: archived,
            query,
        })?),
        Action::Show {
            note_id,
            revision,
            expected_project_binding,
        } => {
            anyhow::ensure!(
                expected_project_binding
                    .as_deref()
                    .is_none_or(|b| b == store.project_binding()),
                "Project binding changed; the reviewed import belongs to another owner"
            );
            Output::Note(store.read(&note_id, revision)?, true)
        }
        Action::History {
            note_id,
            offset,
            limit,
        } => Output::History(store.history(&note_id, offset, limit)?),
        Action::Create {
            note_id,
            title,
            content,
        } => Output::Note(
            store.create(CreateNote {
                note_id,
                title,
                content,
            })?,
            false,
        ),
        Action::PreviewImport { path } => Output::ImportPreview(store.preview_import(&path)?),
        Action::Import {
            note_id,
            title,
            path,
            expected_sha256,
            expected_project_binding,
        } => Output::Note(
            store.import(ImportNote {
                note_id,
                title,
                relative_path: path,
                expected_sha256,
                expected_project_binding,
            })?,
            false,
        ),
        Action::Update {
            note_id,
            expected_revision,
            title,
            content,
        } => Output::Note(
            store.update(
                &note_id,
                UpdateNote {
                    expected_revision,
                    title,
                    content,
                },
            )?,
            false,
        ),
        Action::Archive {
            note_id,
            expected_revision,
        } => Output::Note(
            store.set_archived(&note_id, expected_revision, true)?,
            false,
        ),
        Action::Restore {
            note_id,
            expected_revision,
        } => Output::Note(
            store.set_archived(&note_id, expected_revision, false)?,
            false,
        ),
    };
    let current = registry.load(&workspace.id)?.ok_or_else(|| anyhow::anyhow!("Registered project disappeared during the operation; read back any pending change before retrying"))?;
    anyhow::ensure!(current.id == workspace.id && current.path == workspace.path,
        "Registered project changed during this operation; a submitted change may have been saved to the original owner. Do not replay it automatically");
    Ok(result)
}
enum Output {
    ImportPreview(ImportPreview),
    Page(NotePage),
    Note(NoteRecord, bool),
    History(NoteHistoryPage),
}
impl Output {
    fn print(self, format: OutputFormat) -> anyhow::Result<()> {
        if format == OutputFormat::Json {
            return match self {
                Self::ImportPreview(v) => formats::print_json(&v),
                Self::Page(v) => formats::print_json(&v),
                Self::Note(v, _) => formats::print_json(&v),
                Self::History(v) => formats::print_json(&v),
            };
        }
        match self {
            Self::ImportPreview(preview) => {
                println!(
                    "{} · {} bytes",
                    preview.relative_path, preview.content_bytes
                );
                println!("Project: {}", preview.project_id);
                println!("Project binding: {}", preview.project_binding);
                println!("SHA-256: {}", preview.sha256);
                println!("\n{}", preview.content);
                println!("\nPreview only. Use import with this digest and project binding after reviewing.");
            }
            Self::Page(page) => {
                for n in &page.notes {
                    println!(
                        "{}  r{}  {}{}",
                        n.note_id,
                        n.revision,
                        n.title,
                        if n.archived { " [archived]" } else { "" }
                    );
                }
                println!("{} of {} notes", page.notes.len(), page.total);
                if let Some(next) = page.next_offset {
                    println!("More notes: --offset {next}");
                }
            }
            Self::Note(note, contents) => {
                println!(
                    "{}  r{}  {}{}",
                    note.note_id,
                    note.revision,
                    note.title,
                    if note.archived { " [archived]" } else { "" }
                );
                println!("Project: {}", note.project_id);
                if contents {
                    println!("\n{}", note.content);
                } else {
                    println!("Saved shared note; no model or workflow was started.");
                }
            }
            Self::History(page) => {
                for n in &page.revisions {
                    println!(
                        "r{}  {}  {}{}",
                        n.revision,
                        n.updated_at,
                        n.title,
                        if n.archived { " [archived]" } else { "" }
                    );
                }
                println!("{} of {} revisions", page.revisions.len(), page.total);
                if let Some(next) = page.next_offset {
                    println!("More revisions: --offset {next}");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_domain_is_shared_by_cli_and_http_and_rejects_wrong_project() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let registry = rupu_workspace::WorkspaceStore {
            root: global.join("workspaces"),
        };
        let ws = rupu_workspace::register(&registry, &project).unwrap();
        execute(
            &global,
            Args {
                project: ws.id.clone(),
                action: Action::Create {
                    note_id: "note_cli".into(),
                    title: "Operator context".into(),
                    content: "Shared content".into(),
                },
            },
        )
        .unwrap();
        let store = ProjectNotesStore::new(&global, &ws.id, &project).unwrap();
        assert_eq!(
            store.read("note_cli", None).unwrap().content,
            "Shared content"
        );
        assert!(execute(
            &global,
            Args {
                project: "ws_other".into(),
                action: Action::Show {
                    note_id: "note_cli".into(),
                    revision: None,
                    expected_project_binding: None,
                }
            }
        )
        .is_err());
        assert!(ensure_output_format(OutputFormat::Csv).is_err());
    }
}

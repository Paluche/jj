// Copyright 2020 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use futures::StreamExt as _;
use futures::TryStreamExt as _;
use itertools::Itertools as _;
use jj_lib::commit::Commit;
use jj_lib::copies::CopyRecords;
use jj_lib::matchers::Matcher;
use jj_lib::merge::Diff;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::Repo;
use jj_lib::repo_path::RepoPath;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetFilterPredicate;
use jj_lib::working_copy::SnapshotResult;
use jj_lib::working_copy::SnapshotStats;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::print_conflicted_paths;
use crate::cli_util::print_maybe_snapshot_result_without_newly_tracked;
use crate::cli_util::print_unmatched_explicit_paths;
use crate::cli_util::visit_collapsed_untracked_files;
use crate::command_error::CommandError;
use crate::diff_util::DiffFormat;
use crate::diff_util::get_copy_records;
use crate::formatter::FormatRecorder;
use crate::formatter::FormatterExt as _;
use crate::ui::Ui;

/// Show high-level repo status [default alias: st]
///
/// This includes:
///
/// * The working copy commit and its parents, and a summary of the changes in
///   the working copy (compared to the merged parents)
///
/// * Conflicts in the working copy
///
/// * [Conflicted bookmarks]
///
/// Note: You can use `jj diff --summary -r <rev>` to see the changed files for
/// a specific revision.
///
/// [Conflicted bookmarks]:
///     https://docs.jj-vcs.dev/latest/bookmarks/#conflicts
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct StatusArgs {
    /// Restrict the status display to these paths
    #[arg(value_name = "FILESETS", value_hint = clap::ValueHint::AnyPath)]
    paths: Vec<String>,
    /// Show ignored files as well.
    #[arg(short, long, action = clap::ArgAction::SetTrue)]
    ignored: bool,
}

#[instrument(skip_all)]
pub(crate) async fn cmd_status(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &StatusArgs,
) -> Result<(), CommandError> {
    let (workspace_command, maybe_snapshot_result, _) =
        command.workspace_helper_with_result(ui).await?;
    print_maybe_snapshot_result_without_newly_tracked(
        ui,
        &maybe_snapshot_result,
        workspace_command.env().path_converter(),
    )?;
    let repo = workspace_command.repo();
    let maybe_wc_commit = workspace_command.get_wc_commit().await?;
    let fileset_expression = workspace_command.parse_file_patterns(ui, &args.paths)?;
    let matcher = fileset_expression.to_matcher();
    ui.request_pager();
    let mut formatter = ui.stdout_formatter();
    let formatter = formatter.as_mut();

    if let Some(wc_commit) = &maybe_wc_commit {
        let status =
            collect_working_copy_status(repo.as_ref(), wc_commit, maybe_snapshot_result).await?;
        print_unmatched_explicit_paths(ui, &workspace_command, &fileset_expression, [&status.tree])
            .await?;

        if !status.has_any_tracked_changes() && !status.has_any_untracked_paths() {
            writeln!(formatter, "The working copy has no changes.")?;
        } else {
            if status.has_any_tracked_changes() {
                let mut copy_records = CopyRecords::default();
                for parent in &status.parents {
                    let records =
                        get_copy_records(repo.store(), parent.id(), status.commit.id(), &matcher)
                            .await?;
                    copy_records.add_records(records);
                }
                let diff_renderer = workspace_command.diff_renderer(vec![DiffFormat::Summary]);
                let width = ui.term_width();
                let mut diff_output = FormatRecorder::new(formatter.maybe_color());
                diff_renderer
                    .show_diff(
                        ui,
                        &mut diff_output,
                        Diff::new(&status.parent_tree, &status.tree),
                        &matcher,
                        &copy_records,
                        width,
                    )
                    .await?;
                if !diff_output.data().is_empty() {
                    writeln!(formatter, "Working copy changes:")?;
                    diff_output.replay(formatter)?;
                }
            }

            let mut matching_untracked_paths = status.untracked_paths_matching(&matcher).peekable();
            if matching_untracked_paths.peek().is_some() {
                writeln!(formatter, "Untracked paths:")?;
                visit_collapsed_untracked_files(
                    matching_untracked_paths.map(|p| (p, false)),
                    status.ignored_paths().map(|(p, _)| p),
                    &status.tree,
                    |path, is_dir| {
                        let ui_path = workspace_command.path_converter().format_file_path(path);
                        writeln!(
                            formatter.labeled("diff").labeled("untracked"),
                            "? {ui_path}{}",
                            if is_dir {
                                std::path::MAIN_SEPARATOR_STR
                            } else {
                                ""
                            }
                        )?;
                        Ok(())
                    },
                )
                .await?;
            }
        }

        if args.ignored && status.has_any_ignored_paths() {
            writeln!(formatter, "Ignored paths:")?;
            visit_collapsed_untracked_files(
                status.ignored_paths(),
                status.untracked_paths(),
                &status.tree,
                |path, is_dir| {
                    let ui_path = workspace_command.path_converter().format_file_path(path);
                    writeln!(
                        formatter.labeled("diff").labeled("ignored"),
                        "! {ui_path}{}",
                        if is_dir {
                            std::path::MAIN_SEPARATOR_STR
                        } else {
                            ""
                        }
                    )?;
                    Ok(())
                },
            )
            .await?;
        }

        let template = workspace_command.commit_summary_template();
        write!(formatter, "Working copy  (@) : ")?;
        template.format(&status.commit, formatter).await?;
        writeln!(formatter)?;
        for parent in &status.parents {
            //                "Working copy  (@) : "
            write!(formatter, "Parent commit (@-): ")?;
            template.format(parent, formatter).await?;
            writeln!(formatter)?;
        }

        if status.commit.has_conflict() {
            let conflicts: Vec<_> = status.tree.conflicts_matching(&matcher).collect().await;
            writeln!(
                formatter.labeled("warning").with_heading("Warning: "),
                "There are unresolved conflicts at these paths:"
            )?;
            print_conflicted_paths(conflicts, formatter, workspace_command.path_converter())?;

            let wc_revset = RevsetExpression::commit(status.commit.id().clone());

            // Ancestors with conflicts, excluding the current working copy commit.
            let ancestors_conflicts: Vec<_> = workspace_command
                .attach_revset_evaluator(
                    wc_revset
                        .parents()
                        .ancestors()
                        .filtered(RevsetFilterPredicate::HasConflict)
                        .minus(&workspace_command.env().immutable_expression()),
                )
                .evaluate_to_commit_ids()
                .await?
                .try_collect()
                .await?;

            workspace_command
                .report_repo_conflicts(ui, formatter, repo, ancestors_conflicts)
                .await?;
        } else {
            for parent in &status.parents {
                if parent.has_conflict() {
                    writeln!(
                        formatter.labeled("hint").with_heading("Hint: "),
                        "Conflict in parent commit has been resolved in working copy."
                    )?;
                    break;
                }
            }
        }
    } else {
        writeln!(formatter, "No working copy.")?;
    }

    let conflicted_local_bookmarks = repo
        .view()
        .local_bookmarks()
        .filter(|(_, target)| !target.is_resolved())
        .map(|(bookmark_name, _)| bookmark_name)
        .collect_vec();
    let conflicted_remote_bookmarks = repo
        .view()
        .all_remote_bookmarks()
        .filter(|(_, remote_ref)| !remote_ref.target.is_resolved())
        .map(|(symbol, _)| symbol)
        .collect_vec();
    if !conflicted_local_bookmarks.is_empty() {
        writeln!(
            formatter.labeled("warning").with_heading("Warning: "),
            "These bookmarks have conflicts:"
        )?;
        for name in conflicted_local_bookmarks {
            write!(formatter, "  ")?;
            write!(formatter.labeled("bookmark"), "{}", name.as_symbol())?;
            writeln!(formatter)?;
        }
        writeln!(
            formatter.labeled("hint").with_heading("Hint: "),
            "Use `jj bookmark list` to see details. Use `jj bookmark set <name> -r <rev>` to \
             resolve."
        )?;
    }
    if !conflicted_remote_bookmarks.is_empty() {
        writeln!(
            formatter.labeled("warning").with_heading("Warning: "),
            "These remote bookmarks have conflicts:"
        )?;
        for symbol in conflicted_remote_bookmarks {
            write!(formatter, "  ")?;
            write!(formatter.labeled("bookmark"), "{symbol}")?;
            writeln!(formatter)?;
        }
        writeln!(
            formatter.labeled("hint").with_heading("Hint: "),
            "Use `jj bookmark list` to see details. Resolve by fetching an updated bookmark from \
             the remote."
        )?;
    }

    Ok(())
}

struct WorkingCopyStatus {
    commit: Commit,
    parents: Vec<Commit>,
    parent_tree: MergedTree,
    tree: MergedTree,
    snapshot_stats: SnapshotStats,
}

impl WorkingCopyStatus {
    fn has_any_tracked_changes(&self) -> bool {
        self.tree.tree_ids() != self.parent_tree.tree_ids()
    }

    fn has_any_untracked_paths(&self) -> bool {
        !self.snapshot_stats.untracked_paths.is_empty()
    }

    fn untracked_paths(&self) -> impl Iterator<Item = &RepoPath> {
        self.snapshot_stats
            .untracked_paths
            .keys()
            .map(AsRef::as_ref)
    }

    fn untracked_paths_matching(&self, matcher: &dyn Matcher) -> impl Iterator<Item = &RepoPath> {
        self.untracked_paths().filter(|path| matcher.matches(path))
    }

    fn has_any_ignored_paths(&self) -> bool {
        !self.snapshot_stats.ignored_paths.is_empty()
    }

    fn ignored_paths(&self) -> impl Iterator<Item = (&RepoPath, bool)> {
        self.snapshot_stats
            .ignored_paths
            .iter()
            .map(|(p, b)| (p.as_ref(), *b))
    }
}

async fn collect_working_copy_status(
    repo: &dyn Repo,
    commit: &Commit,
    maybe_snapshot_result: Option<SnapshotResult>,
) -> Result<WorkingCopyStatus, CommandError> {
    let commit = commit.clone();
    let parents = commit.parents().await?;
    let parent_tree = commit.parent_tree(repo.index()).await?;
    let tree = commit.tree();

    Ok(WorkingCopyStatus {
        commit,
        parents,
        parent_tree,
        tree,
        snapshot_stats: maybe_snapshot_result.map_or(SnapshotStats::default(), |r| r.stats),
    })
}

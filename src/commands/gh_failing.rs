//! `gh runs-show-failing-gql`: the repos whose CI/CD is failing, found with
//! a handful of GraphQL requests for the whole fleet instead of a REST
//! request per repo.
//!
//! GraphQL cannot list workflow runs, but it can reach the check suites of
//! a commit, and every workflow run is one: so the question asked is "does
//! the head commit of the default branch carry a failed check suite?". One
//! query asks it of `REPOS_PER_QUERY` repos, each under its own alias
//! (`r0: repository(...) r1: ...`), as `gh prune-ci-gql-batch` does.
//!
//! All the network work happens first; the output is then printed per repo
//! and in config order through the usual data runner, so headers, `--terse`
//! and `--no-output` behave as for every other command.

use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::commands::gh::github_repo_id;
use crate::config::AppConfig;
use crate::git_url::RepoId;
use crate::github::{Github, PAGE_SIZE, github};
use crate::runner;

/// Repos per query. Measured on a 260-repo fleet: 20 per query, 8 queries at
/// once, answers in about 4.5s, where 50 per query, 4 at once, took 10s (a
/// big query is slow on GitHub's side, so more, smaller ones win).
const REPOS_PER_QUERY: usize = 20;
/// Queries in flight at once.
const QUERY_CONCURRENCY: usize = 8;

/// The check-suite conclusions that mean the CI/CD is broken. `CANCELLED`
/// and `SKIPPED` are not among them: a run superseded by a newer one is
/// cancelled without anything being wrong.
const FAILING: [&str; 3] = ["FAILURE", "TIMED_OUT", "STARTUP_FAILURE"];

#[derive(Debug, Deserialize)]
struct RepoNode {
    #[serde(rename = "defaultBranchRef")]
    default_branch_ref: Option<BranchRef>,
}

#[derive(Debug, Deserialize)]
struct BranchRef {
    target: Option<Target>,
}

#[derive(Debug, Deserialize)]
struct Target {
    #[serde(rename = "checkSuites")]
    check_suites: Option<Suites>,
}

#[derive(Debug, Deserialize)]
struct Suites {
    nodes: Vec<Option<Suite>>,
}

#[derive(Debug, Deserialize)]
struct Suite {
    conclusion: Option<String>,
    app: Option<App>,
    #[serde(rename = "workflowRun")]
    workflow_run: Option<Run>,
}

#[derive(Debug, Deserialize)]
struct App {
    name: String,
}

#[derive(Debug, Deserialize)]
struct Run {
    url: String,
    workflow: Workflow,
}

#[derive(Debug, Deserialize)]
struct Workflow {
    name: String,
}

/// One query with an aliased `repository` per entry (`r<i>`). Owner and
/// name are variables (`$o<i>`, `$n<i>`), never query text.
fn failing_query(ids: &[&RepoId]) -> (String, Value) {
    let mut vars = Vec::new();
    let mut body = String::new();
    let mut variables = serde_json::Map::new();
    for (i, id) in ids.iter().enumerate() {
        vars.push(format!("$o{i}:String!,$n{i}:String!"));
        variables.insert(format!("o{i}"), json!(id.owner));
        variables.insert(format!("n{i}"), json!(id.name));
        let _ = write!(
            body,
            "r{i}:repository(owner:$o{i},name:$n{i}){{defaultBranchRef{{target{{...on Commit{{\
             checkSuites(first:{PAGE_SIZE}){{nodes{{conclusion app{{name}} \
             workflowRun{{url workflow{{name}}}}}}}}}}}}}}}} "
        );
    }
    (
        format!("query({}){{{}}}", vars.join(","), body.trim_end()),
        Value::Object(variables),
    )
}

/// The failing check suites of a repo, a line each (`<workflow>: <conclusion>
/// <run url>`), or None when there is none: nothing failed, nothing ran, or
/// the repo has no commits.
fn failing_lines(repo: RepoNode) -> Option<String> {
    let suites = repo.default_branch_ref?.target?.check_suites?;
    let lines: Vec<String> = suites
        .nodes
        .into_iter()
        .flatten()
        .filter_map(|suite| {
            let conclusion = suite.conclusion.filter(|c| FAILING.contains(&c.as_str()))?;
            let conclusion = conclusion.to_lowercase();
            Some(match (suite.workflow_run, suite.app) {
                (Some(run), _) => format!("{}: {conclusion} {}", run.workflow.name, run.url),
                (None, Some(app)) => format!("{}: {conclusion}", app.name),
                (None, None) => conclusion,
            })
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// What is failing in every repo of `ids`, one result per repo, in order.
/// GitHub answers a batch with data for the repos that resolved and an
/// error per repo that did not, so a bad repo fails alone.
async fn fetch_batch(gh: &Github, ids: &[&RepoId]) -> Vec<Result<Option<String>, String>> {
    let (query, variables) = failing_query(ids);
    let response = match gh
        .graphql::<HashMap<String, Option<RepoNode>>>(&query, variables)
        .await
    {
        Ok(r) => r,
        Err(e) => return vec![Err(format!("{e:#}")); ids.len()],
    };
    let mut errors: Vec<Option<String>> = vec![None; ids.len()];
    let mut named_any = false;
    for e in &response.errors {
        if let Some(i) = e
            .alias()
            .and_then(|a| a.strip_prefix('r'))
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&i| i < ids.len())
        {
            errors[i] = Some(e.message.clone());
            named_any = true;
        }
    }
    // An error that names none of the repos fails the whole batch.
    if let Some(e) = response.errors.first()
        && !named_any
    {
        return vec![Err(e.message.clone()); ids.len()];
    }
    let mut data = response.data.unwrap_or_default();
    errors
        .into_iter()
        .enumerate()
        .map(|(i, error)| {
            error.map_or_else(
                || {
                    data.remove(&format!("r{i}"))
                        .flatten()
                        .map(failing_lines)
                        .ok_or_else(|| "GraphQL query returned no repository".to_string())
                },
                Err,
            )
        })
        .collect()
}

/// Print the repos whose default branch head has a failed check suite, with
/// what failed; see the module documentation. Every repo is asked before
/// anything is printed, so every error is reported, under its repo, whether
/// or not `--no-stop` was given.
pub fn runs_show_failing_gql(config: &AppConfig, projects: &[Utf8PathBuf]) -> Result<()> {
    let base = runner::current_dir()?;

    // Which repos are on GitHub, and as which owner/name: git2 reads only.
    let mut outcomes: HashMap<Utf8PathBuf, Result<Option<String>, String>> = HashMap::new();
    let mut repos: Vec<(Utf8PathBuf, RepoId)> = Vec::new();
    for project in projects {
        let path = runner::absolute(project, &base);
        match github_repo_id(&path) {
            Ok(None) => {}
            Ok(Some(id)) => repos.push((path, id)),
            Err(e) => {
                outcomes.insert(path, Err(format!("{e:#}")));
            }
        }
    }

    if !repos.is_empty() {
        let gh = github()?;
        let ids: Vec<&RepoId> = repos.iter().map(|(_, id)| id).collect();
        let results = gh.block_on(
            stream::iter(ids.chunks(REPOS_PER_QUERY))
                .map(|batch| fetch_batch(gh, batch))
                .buffered(QUERY_CONCURRENCY)
                .collect::<Vec<_>>(),
        );
        for ((path, _), result) in repos.iter().zip(results.into_iter().flatten()) {
            outcomes.insert(path.clone(), result);
        }
    }

    // The work is all done, so stopping at the first failing repo would
    // only hide the rest.
    let mut render = config.clone();
    render.no_stop = true;
    runner::print_if_data(&render, projects, |p: &Utf8Path| match outcomes.get(p) {
        None => Ok(None),
        Some(Ok(data)) => Ok(data.clone()),
        Some(Err(e)) => Err(anyhow::anyhow!("{e}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(o: &str, n: &str) -> RepoId {
        RepoId {
            owner: o.to_string(),
            name: n.to_string(),
        }
    }

    #[test]
    fn query_aliases_each_repo_and_keeps_names_in_variables() {
        let a = id("o", "a");
        let b = id("o\"", "b");
        let (q, vars) = failing_query(&[&a, &b]);
        assert!(
            q.starts_with("query($o0:String!,$n0:String!,$o1:String!,$n1:String!){"),
            "{q}"
        );
        assert!(
            q.contains(
                "r1:repository(owner:$o1,name:$n1){defaultBranchRef{target{...on Commit{checkSuites(first:100){nodes{conclusion app{name} workflowRun{url workflow{name}}}}}}}}"
            ),
            "{q}"
        );
        assert_eq!(q.matches('{').count(), q.matches('}').count(), "{q}");
        assert_eq!(vars, json!({"o0": "o", "n0": "a", "o1": "o\"", "n1": "b"}));
    }

    fn repo(json: &str) -> RepoNode {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn only_failed_suites_are_reported() {
        let node = repo(
            r#"{"defaultBranchRef":{"target":{"checkSuites":{"nodes":[
                {"conclusion":null,"app":{"name":"Claude"},"workflowRun":null},
                {"conclusion":"SUCCESS","app":{"name":"GitHub Actions"},
                 "workflowRun":{"url":"https://x/1","workflow":{"name":"CI"}}},
                {"conclusion":"CANCELLED","app":{"name":"GitHub Actions"},
                 "workflowRun":{"url":"https://x/2","workflow":{"name":"Old"}}},
                {"conclusion":"FAILURE","app":{"name":"GitHub Actions"},
                 "workflowRun":{"url":"https://x/3","workflow":{"name":"Docs"}}},
                null,
                {"conclusion":"TIMED_OUT","app":{"name":"Other CI"},"workflowRun":null}
            ]}}}}"#,
        );
        assert_eq!(
            failing_lines(node).as_deref(),
            Some("Docs: failure https://x/3\nOther CI: timed_out")
        );
    }

    #[test]
    fn a_green_empty_or_commitless_repo_reports_nothing() {
        for json in [
            r#"{"defaultBranchRef":null}"#,
            r#"{"defaultBranchRef":{"target":{}}}"#,
            r#"{"defaultBranchRef":{"target":{"checkSuites":{"nodes":[]}}}}"#,
            r#"{"defaultBranchRef":{"target":{"checkSuites":{"nodes":[
                {"conclusion":"SUCCESS","app":null,"workflowRun":null}]}}}}"#,
        ] {
            assert_eq!(failing_lines(repo(json)), None, "{json}");
        }
    }
}

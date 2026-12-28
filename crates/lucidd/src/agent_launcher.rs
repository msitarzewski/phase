// SPDX-License-Identifier: AGPL-3.0-or-later

//! Foreground coding-agent launchers using ephemeral, loopback-only configuration.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use clap::Args;
use lucidd::ollama::{
    public_model_alias, HEADER_LOCAL_ONLY, HEADER_LUCID_SERVER, HEADER_RESOLVED_MODEL,
};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Value};

const DESKTOP: &str = "http://127.0.0.1:11435";
const STANDALONE: &str = "http://127.0.0.1:11434";

#[derive(Debug, Args)]
pub(super) struct LaunchArgs {
    /// LUCID HTTP URL on loopback. Defaults to the Desktop daemon, then standalone.
    #[arg(long)]
    endpoint: Option<String>,
    /// Chat model alias, content ID, or auto.
    #[arg(long, default_value = "auto")]
    model: String,
    /// Keep inference on this device, including when the selected model's plan changes.
    #[arg(long)]
    local_only: bool,
    /// Print the generated launch settings as JSON without starting the agent.
    #[arg(long)]
    print_env: bool,
    /// Additional agent arguments after --.
    #[arg(last = true)]
    extra: Vec<OsString>,
}

#[derive(Clone, Copy)]
pub(super) enum Agent {
    Pi,
    OpenCode,
    Claude,
}

impl Agent {
    fn binary(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::OpenCode => "opencode",
            Self::Claude => "claude",
        }
    }

    fn install_guide(self) -> &'static str {
        match self {
            Self::Pi => "https://pi.dev/",
            Self::OpenCode => "https://opencode.ai/docs/",
            Self::Claude => "https://code.claude.com/docs/",
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModelList {
    data: Vec<ReadyModel>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReadyModel {
    id: String,
    context_length: u32,
    max_output_tokens: u32,
    tools: bool,
}

fn loopback_endpoint(raw: &str) -> Result<Url> {
    let validated = super::validate_loopback_api_base(raw)
        .map_err(|_| anyhow::anyhow!("--endpoint must be a loopback HTTP URL"))?;
    let mut url = Url::parse(&validated)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "/" | "/v1")
    {
        bail!("--endpoint must be a loopback HTTP base URL, optionally ending in /v1");
    }
    if url.host_str() == Some("localhost") {
        url.set_host(Some("127.0.0.1"))
            .map_err(|_| anyhow::anyhow!("could not normalize the loopback host"))?;
    }
    url.set_path("/");
    Ok(url)
}

async fn detect_endpoint(client: &Client, endpoint: Option<&str>) -> Result<Url> {
    if let Some(endpoint) = endpoint {
        return loopback_endpoint(endpoint);
    }
    for candidate in [DESKTOP, STANDALONE] {
        let base = loopback_endpoint(candidate)?;
        let response = client
            .get(base.join("api/version")?)
            .timeout(Duration::from_millis(800))
            .send()
            .await;
        if response.is_ok_and(|response| {
            response.status().is_success()
                && response
                    .headers()
                    .get(HEADER_LUCID_SERVER)
                    .is_some_and(|v| v == "lucidd")
        }) {
            return Ok(base);
        }
    }
    bail!("no compatible LUCID daemon on ports 11435 or 11434. Start LUCID Desktop or lucidd, or pass --endpoint");
}

async fn preflight(client: &Client, base: &Url, args: &LaunchArgs) -> Result<ReadyModel> {
    let mut request = client
        .get(base.join("v1/models")?)
        .query(&[("model", &args.model)]);
    if args.local_only {
        request = request.header(HEADER_LOCAL_ONLY, "true");
    }
    let response = request
        .send()
        .await
        .context("could not query LUCID's model catalog")?;
    if response.status() == StatusCode::SERVICE_UNAVAILABLE {
        if args.local_only {
            bail!(
                "no on-device chat model matches --model. Check your local models and slice quorum"
            );
        }
        bail!("no ready chat model matches --model. Check your local models, authorized peers and slice quorum");
    }
    if !response.status().is_success() {
        bail!(
            "LUCID model readiness check returned HTTP {}",
            response.status()
        );
    }
    let selected = response
        .headers()
        .get(HEADER_RESOLVED_MODEL)
        .and_then(|value| value.to_str().ok())
        .and_then(|alias| lucidd::registry::normalize_model_alias(alias).ok())
        .context("daemon did not report model readiness. Update LUCID Desktop or lucidd")?;
    let list: ModelList = response
        .json()
        .await
        .context("invalid LUCID model readiness response")?;
    let [model] = <[_; 1]>::try_from(list.data)
        .map_err(|_| anyhow::anyhow!("expected exactly one ready chat model"))?;
    if model.id != selected
        || model.context_length == 0
        || model.max_output_tokens == 0
        || model.max_output_tokens > model.context_length
    {
        bail!("invalid LUCID model readiness metadata");
    }
    Ok(model)
}

/// Public Pool models are left out: they refuse tools, and agents always send them.
fn is_valid_ready_model(model: &ReadyModel) -> bool {
    !model.id.trim().is_empty()
        && public_model_alias(&model.id).is_none()
        && model.context_length > 0
        && model.max_output_tokens > 0
        && model.max_output_tokens <= model.context_length
}

fn canonical_model_key(id: &str) -> String {
    let lower = id.trim().to_ascii_lowercase();
    lower.strip_suffix(":latest").unwrap_or(&lower).to_owned()
}

fn merge_catalog(selected: &ReadyModel, fetched: Vec<ReadyModel>) -> Vec<ReadyModel> {
    let mut merged = Vec::with_capacity(fetched.len() + 1);
    let mut seen = std::collections::HashSet::new();
    seen.insert(canonical_model_key(&selected.id));
    merged.push(selected.clone());
    for entry in fetched {
        if !is_valid_ready_model(&entry) {
            continue;
        }
        if seen.insert(canonical_model_key(&entry.id)) {
            merged.push(entry);
        }
    }
    merged
}

async fn fetch_catalog(
    client: &Client,
    base: &Url,
    local_only: bool,
    selected: &ReadyModel,
) -> Vec<ReadyModel> {
    let Ok(url) = base.join("v1/models") else {
        return vec![selected.clone()];
    };
    let mut request = client.get(url);
    if local_only {
        request = request.header(HEADER_LOCAL_ONLY, "true");
    }
    let Ok(response) = request.send().await else {
        return vec![selected.clone()];
    };
    if !response.status().is_success() {
        return vec![selected.clone()];
    }
    let Ok(list) = response.json::<ModelList>().await else {
        return vec![selected.clone()];
    };
    merge_catalog(selected, list.data)
}

// Pin provider and endpoint to this launch. Other arguments retain their
// original OsString boundaries, including spaces and non-UTF-8 paths.
fn validate_extra(agent: Agent, args: &[OsString]) -> Result<()> {
    for arg in args {
        let Some(arg) = arg.to_str() else { continue };
        if arg == "--" {
            break;
        }
        let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
        if match agent {
            Agent::Pi => matches!(flag, "--provider" | "--model" | "--models" | "--api-key"),
            Agent::OpenCode => {
                matches!(flag, "--model" | "-m" | "--server" | "--standalone")
                    || flag.starts_with("-m") && !flag.starts_with("--")
            }
            Agent::Claude => false,
        } {
            bail!("the launcher supplies the model and endpoint. Use lucidd's --model or --endpoint before --");
        }
    }
    Ok(())
}

fn pi_session_directory(
    extra: &[OsString],
    home: Option<&Path>,
    cwd: &Path,
    agent_dir: Option<OsString>,
    session_dir: Option<OsString>,
) -> Result<Option<PathBuf>> {
    if extra.iter().take_while(|arg| *arg != "--").any(|arg| {
        arg == "--no-session"
            || arg == "--session-dir"
            || arg
                .to_str()
                .is_some_and(|arg| arg.starts_with("--session-dir="))
    }) {
        return Ok(None);
    }
    if let Some(dir) = session_dir.filter(|dir| !dir.is_empty()) {
        return Ok(Some(PathBuf::from(dir)));
    }

    let agent_dir = match agent_dir.filter(|dir| !dir.is_empty()) {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            match dir.strip_prefix("~") {
                Ok(path) => home
                    .context("cannot resolve Pi's home directory")?
                    .join(path),
                Err(_) => dir,
            }
        }
        None => home
            .context("cannot resolve Pi's home directory")?
            .join(".pi/agent"),
    };
    // Pi keeps each project's sessions under the agent directory. Passing
    // only the session root would hide that project's existing transcripts.
    let cwd = cwd.to_string_lossy();
    let cwd = cwd.strip_prefix(['/', '\\']).unwrap_or(&cwd);
    let project = cwd.replace(['/', '\\', ':'], "-");
    Ok(Some(
        agent_dir.join("sessions").join(format!("--{project}--")),
    ))
}

fn pi_bundled_path(home: Option<&Path>, inherited: Option<&OsStr>) -> Result<Option<OsString>> {
    let Some(bin) = home
        .map(|home| home.join(".pi/agent/bin"))
        .filter(|bin| bin.is_dir())
    else {
        return Ok(None);
    };
    let paths = std::iter::once(bin).chain(inherited.into_iter().flat_map(std::env::split_paths));
    Ok(Some(
        std::env::join_paths(paths).context("could not prepend Pi's bundled tools to PATH")?,
    ))
}

fn launch_config(
    agent: Agent,
    base_url: &Url,
    model: &ReadyModel,
    catalog: &[ReadyModel],
    local_only: bool,
) -> Value {
    let headers = if local_only {
        json!({ (HEADER_LOCAL_ONLY): "true" })
    } else {
        json!({})
    };
    let models = if catalog.is_empty() {
        std::slice::from_ref(model)
    } else {
        catalog
    };
    match agent {
        Agent::Pi => {
            let entries: Vec<Value> = models
                .iter()
                .map(|entry| {
                    json!({
                        "id": entry.id,
                        "name": entry.id,
                        "input": ["text"],
                        "contextWindow": entry.context_length,
                        "maxTokens": entry.max_output_tokens,
                        "reasoning": false
                    })
                })
                .collect();
            json!({
                "providers": { "lucid": {
                    "name": "LUCID",
                    "baseUrl": base_url.as_str(),
                    "api": "openai-completions",
                    "apiKey": "lucid",
                    "headers": headers,
                    "models": entries
                }}
            })
        }
        Agent::OpenCode => {
            let mut model_map = serde_json::Map::with_capacity(models.len());
            for entry in models {
                model_map.insert(
                    entry.id.clone(),
                    json!({
                        "name": entry.id,
                        "limit": { "context": entry.context_length, "output": entry.max_output_tokens },
                        "capabilities": { "tools": entry.tools, "input": ["text"] }
                    }),
                );
            }
            let mut config = json!({
                "model": format!("lucid/{}", model.id),
                "enabled_providers": ["lucid"],
                "providers": { "lucid": {
                    "name": "LUCID",
                    "package": "@opencode/ai/providers/openai-compatible",
                    "settings": { "baseURL": base_url.as_str(), "apiKey": "lucid" },
                    "headers": headers,
                    "models": Value::Object(model_map)
                }}
            });
            // OpenCode 2.4.2 still includes tool schemas with tools=false.
            // For a text-only model, omit those schemas at their source.
            if !model.tools {
                config["permissions"] = json!([{"action": "*", "resource": "*", "effect": "deny"}]);
            }
            config
        }
        Agent::Claude => unreachable!("Claude is handled before loading a configuration"),
    }
}

pub(super) async fn run(agent: Agent, args: LaunchArgs) -> Result<()> {
    if matches!(agent, Agent::Claude) {
        bail!("Claude Code needs an Anthropic Messages API (/v1/messages), which this LUCID daemon does not expose. Use `lucidd pi` or `lucidd opencode`");
    }
    validate_extra(agent, &args.extra)?;
    if public_model_alias(&args.model).is_some() {
        bail!("--model cannot be a Public Pool model. Coding agents need tools, so choose a model on this computer or in your Trusted Circle");
    }
    lucidd::registry::normalize_model_alias(&args.model).context("invalid --model name")?;
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(400))
        .timeout(Duration::from_secs(12))
        .build()?;
    let endpoint = detect_endpoint(&client, args.endpoint.as_deref()).await?;
    let model = preflight(&client, &endpoint, &args).await?;
    let catalog = fetch_catalog(&client, &endpoint, args.local_only, &model).await;
    let api = endpoint.join("v1")?;
    if catalog.len() > 1 {
        eprintln!(
            "LUCID -> {api} · model {} ({} models available)",
            model.id,
            catalog.len()
        );
    } else {
        eprintln!("LUCID -> {api} · model {}", model.id);
    }
    let config = launch_config(agent, &api, &model, &catalog, args.local_only);
    let (pi_sessions, pi_path) = if matches!(agent, Agent::Pi) {
        let home = dirs::home_dir();
        (
            pi_session_directory(
                &args.extra,
                home.as_deref(),
                &std::env::current_dir()?,
                std::env::var_os("PI_CODING_AGENT_DIR"),
                std::env::var_os("PI_CODING_AGENT_SESSION_DIR"),
            )?,
            pi_bundled_path(home.as_deref(), std::env::var_os("PATH").as_deref())?,
        )
    } else {
        (None, None)
    };
    if args.print_env {
        let plan = match agent {
            Agent::Pi => json!({
                "agent": "pi",
                "env": { "PI_CODING_AGENT_DIR": "<temporary directory>", "PI_OFFLINE": "1" },
                "models.json": config,
                "session_dir": pi_sessions.as_ref().map(|path| path.to_string_lossy()),
            }),
            Agent::OpenCode => json!({
                "agent": "opencode",
                "env": {
                    "XDG_CONFIG_HOME": "<temporary directory>",
                    "OPENCODE_CONFIG_CONTENT": config.to_string(),
                    "OPENCODE_DISABLE_PROJECT_CONFIG": "1",
                    "OPENCODE_DISABLE_MODELS_FETCH": "1",
                    "OPENCODE_DISABLE_CLAUDE_CODE": "1",
                    "OPENCODE_DISABLE_AUTOUPDATE": "1"
                }
            }),
            Agent::Claude => unreachable!(),
        };
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }

    let dir = tempfile::Builder::new().prefix("lucid-agent-").tempdir()?;
    let mut command = tokio::process::Command::new(agent.binary());
    command
        .env("NO_PROXY", "localhost,127.0.0.1,::1,[::1]")
        .env("no_proxy", "localhost,127.0.0.1,::1,[::1]")
        .kill_on_drop(true);
    match agent {
        Agent::Pi => {
            std::fs::write(dir.path().join("models.json"), serde_json::to_vec(&config)?)?;
            command
                .env("PI_CODING_AGENT_DIR", dir.path())
                .env("PI_OFFLINE", "1")
                .args(["--provider", "lucid", "--model", &model.id]);
            if let Some(sessions) = pi_sessions {
                command.arg("--session-dir").arg(sessions);
            }
            if let Some(path) = pi_path {
                command.env("PATH", path);
            }
            if !model.tools {
                command.arg("--no-tools");
            }
        }
        Agent::OpenCode => {
            command
                .env_remove("OPENCODE_CONFIG")
                .env_remove("OPENCODE_CONFIG_DIR")
                .env("XDG_CONFIG_HOME", dir.path())
                .env("OPENCODE_CONFIG_CONTENT", config.to_string())
                .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
                .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
                .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
                .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
                .arg("--standalone");
        }
        Agent::Claude => unreachable!(),
    }
    command.args(args.extra);
    let status = command.status().await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "{} was not found on PATH. Install it from {} and retry",
                agent.binary(),
                agent.install_guide()
            )
        } else {
            anyhow::anyhow!("could not start {}: {error}", agent.binary())
        }
    })?;
    if !status.success() {
        bail!("{} exited with {status}", agent.binary());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn launcher_parses_all_commands_and_os_arguments_after_separator() {
        for name in ["pi", "opencode", "claude"] {
            let cli = super::super::Cli::try_parse_from([
                "lucidd",
                name,
                "--local-only",
                "--print-env",
                "--endpoint",
                "http://localhost:11435/v1",
                "--",
                "--prompt",
                "with spaces",
            ])
            .unwrap();
            let args = match cli.command.unwrap() {
                super::super::Command::Pi(args)
                | super::super::Command::Opencode(args)
                | super::super::Command::Claude(args) => args,
                cmd => panic!("unexpected subcommand {cmd:?}"),
            };
            assert_eq!(args.model, "auto");
            assert!(args.local_only && args.print_env);
            assert_eq!(args.extra, ["--prompt", "with spaces"]);
        }
    }

    #[test]
    fn launcher_validates_strict_loopback_urls() {
        for (raw, want) in [
            ("http://localhost:11435/v1/", "http://127.0.0.1:11435/"),
            ("http://127.0.0.1:11434", "http://127.0.0.1:11434/"),
            ("http://[::1]:11435", "http://[::1]:11435/"),
        ] {
            assert_eq!(loopback_endpoint(raw).unwrap().as_str(), want);
        }
        for raw in [
            "https://127.0.0.1:11434",
            "http://0.0.0.0:11434",
            "http://127.0.0.1.attacker.test:11434",
            "http://192.168.0.2",
            "http://root:pass@127.0.0.1",
            "http://127.0.0.1/api",
            "http://127.0.0.1/?q=1",
            "http://127.0.0.1/#fragment",
        ] {
            assert!(loopback_endpoint(raw).is_err(), "allowed {raw:?}");
        }
    }

    #[test]
    fn launcher_config_pins_model_limits_and_local_only_header() {
        let base = Url::parse("http://127.0.0.1:11435/v1").unwrap();
        let model = ReadyModel {
            id: "code:latest".to_owned(),
            context_length: 32_768,
            max_output_tokens: 8192,
            tools: true,
        };
        let second = ReadyModel {
            id: "deepseek-v4-flash:0731".to_owned(),
            context_length: 65_536,
            max_output_tokens: 8192,
            tools: true,
        };
        let catalog = merge_catalog(
            &model,
            vec![
                ReadyModel {
                    id: "code".to_owned(),
                    context_length: 32_768,
                    max_output_tokens: 8192,
                    tools: true,
                },
                second.clone(),
            ],
        );
        assert_eq!(
            catalog.len(),
            2,
            "duplicate :latest alias must be deduplicated"
        );
        let pi = launch_config(Agent::Pi, &base, &model, &catalog, true);
        let pi = &pi["providers"]["lucid"];
        assert_eq!(pi["headers"][HEADER_LOCAL_ONLY], "true");
        assert_eq!(pi["baseUrl"], base.as_str());
        assert_eq!(pi["models"][0]["contextWindow"], 32_768);
        assert_eq!(pi["models"][1]["id"], "deepseek-v4-flash:0731");
        let open = launch_config(Agent::OpenCode, &base, &model, &catalog, true);
        assert_eq!(open["model"], "lucid/code:latest");
        assert_eq!(open["enabled_providers"], json!(["lucid"]));
        let provider = &open["providers"]["lucid"];
        assert_eq!(provider["headers"][HEADER_LOCAL_ONLY], "true");
        assert_eq!(provider["settings"]["baseURL"], base.as_str());
        assert_eq!(provider["models"]["code:latest"]["limit"]["output"], 8192);
        assert_eq!(
            provider["models"]["code:latest"]["capabilities"]["tools"],
            true
        );
        assert_eq!(
            provider["models"]["deepseek-v4-flash:0731"]["limit"]["context"],
            65_536
        );
        assert!(open.get("permissions").is_none());
        let text_only = ReadyModel {
            tools: false,
            ..model
        };
        let open = launch_config(
            Agent::OpenCode,
            &base,
            &text_only,
            std::slice::from_ref(&text_only),
            false,
        );
        assert_eq!(open["permissions"][0]["effect"], "deny");
        assert!(launch_config(
            Agent::Pi,
            &base,
            &text_only,
            std::slice::from_ref(&text_only),
            false
        )["providers"]["lucid"]["headers"]
            .get(HEADER_LOCAL_ONLY)
            .is_none());
    }

    #[test]
    fn pi_keeps_sessions_in_the_original_agent_dir_and_project_folder() {
        let home = Path::new("/users/example");
        let cwd = Path::new("/work/project");
        for (agent_dir, root) in [
            (None, home.join(".pi/agent")),
            (Some("/custom/agent".into()), PathBuf::from("/custom/agent")),
            (Some("~/custom/agent".into()), home.join("custom/agent")),
        ] {
            assert_eq!(
                pi_session_directory(&[], Some(home), cwd, agent_dir, None).unwrap(),
                Some(root.join("sessions/--work-project--"))
            );
        }
        assert_eq!(
            pi_session_directory(&[], Some(home), cwd, None, Some("custom sessions".into()))
                .unwrap(),
            Some(PathBuf::from("custom sessions"))
        );
    }

    #[test]
    fn pi_preserves_session_options_before_the_agent_argument_separator() {
        let home = Path::new("/users/example");
        let cwd = Path::new("/work/project");
        for args in [
            vec!["--no-session".into()],
            vec!["--session-dir".into(), "my sessions".into()],
            vec!["--session-dir=my sessions".into()],
        ] {
            assert_eq!(
                pi_session_directory(&args, Some(home), cwd, None, None).unwrap(),
                None
            );
        }
        let args = ["--".into(), "--no-session".into()];
        assert!(pi_session_directory(&args, Some(home), cwd, None, None)
            .unwrap()
            .is_some());
    }

    #[test]
    fn pi_prepends_existing_bundled_tools_and_preserves_path_order() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".pi/agent/bin");
        let inherited = [home.path().join("first"), home.path().join("second")];
        let path = std::env::join_paths(&inherited).unwrap();
        assert!(pi_bundled_path(Some(home.path()), Some(&path))
            .unwrap()
            .is_none());
        std::fs::create_dir_all(&bin).unwrap();
        let path = pi_bundled_path(Some(home.path()), Some(&path))
            .unwrap()
            .unwrap();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [bin, inherited[0].clone(), inherited[1].clone()]
        );
    }

    #[tokio::test]
    async fn coding_agents_never_get_public_pool_models() {
        let model = |id: &str| ReadyModel {
            id: id.into(),
            context_length: 8192,
            max_output_tokens: 4096,
            tools: true,
        };
        let catalog = merge_catalog(
            &model("home:latest"),
            vec![model("public-pool/qwen:latest"), model("circle:latest")],
        );
        let ids: Vec<_> = catalog.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["home:latest", "circle:latest"]);

        // Refused with the reason, before anything is contacted.
        for name in ["public-pool/qwen", "Public-Pool/qwen:latest"] {
            let args = LaunchArgs {
                endpoint: None,
                model: name.into(),
                local_only: false,
                print_env: true,
                extra: Vec::new(),
            };
            let error = run(Agent::Pi, args).await.unwrap_err().to_string();
            assert!(error.contains("Coding agents need tools"), "{error}");
        }
    }

    #[test]
    fn launcher_prevents_passthrough_from_overriding_routing() {
        assert!(validate_extra(Agent::Pi, &["--provider=openai".into()]).is_err());
        assert!(validate_extra(
            Agent::OpenCode,
            &["run".into(), "-m".into(), "openai/example".into()]
        )
        .is_err());
        assert!(validate_extra(Agent::OpenCode, &["--server=http://example.test".into()]).is_err());
        assert!(validate_extra(
            Agent::OpenCode,
            &["run".into(), "prompt with spaces".into()]
        )
        .is_ok());
    }
}

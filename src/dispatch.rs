//! Command dispatcher: the engine's commands by name with JSON arguments
//! (camelCase args). Used by the integration tests and handy for scripting
//! the engine; the `skillbridge` CLI calls the engine directly.

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::studio::Studio;
use crate::telemetry::TelemetrySampler;
use crate::workspace::{AppConfig, HelperDef, Playbook};
use crate::{Error, Result};

fn arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T> {
    let v = args.get(key).cloned().unwrap_or(Value::Null);
    serde_json::from_value(v).map_err(|e| Error::Other(format!("argument `{key}`: {e}")))
}

fn opt_arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => arg(args, key).map(Some),
    }
}

/// A run's model backend from its config: `backend` ("claude" | "openrouter"),
/// `openrouter_model`, `openrouter_cap_usd` (optional, unset: no per-run cap),
/// `openrouter_max_tokens`. Absent: None (Claude, unchanged).
fn or_cfg_arg(a: &Value) -> Result<Option<crate::sandbox::openrouter::OrCfg>> {
    crate::sandbox::openrouter::OrCfg::from_args(opt_arg::<String>(a, "backend")?.as_deref(), opt_arg::<String>(a, "openrouter_model")?, opt_arg::<f64>(a, "openrouter_cap_usd")?, opt_arg::<u32>(a, "openrouter_max_tokens")?).map_err(Error::Other)
}

fn ok<T: serde::Serialize>(v: T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| Error::Other(e.to_string()))
}

#[derive(Deserialize)]
pub struct HelperInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub params: Option<serde_json::Map<String, Value>>,
}

impl HelperInput {
    pub fn into_def(self) -> (HelperDef, String) {
        let def = HelperDef {
            name: self.name,
            description: self.description,
            app: self.app.filter(|s| !s.is_empty()),
            tool: self.tool.filter(|s| !s.is_empty()),
            params: self
                .params
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(k, v)| {
                    let v = match v {
                        Value::String(s) if !s.is_empty() => toml::Value::String(s),
                        Value::Bool(b) => toml::Value::Boolean(b),
                        Value::Number(n) => n.as_i64().map(toml::Value::Integer).or_else(|| n.as_f64().map(toml::Value::Float))?,
                        _ => return None,
                    };
                    Some((k, v))
                })
                .collect(),
        };
        (def, self.icon.unwrap_or_else(|| "wrench".into()))
    }
}

/// Plays the mounted workspace's boot prompt once, offline, on a fresh inbox.
pub async fn boot_run(studio: &Studio) -> Result<()> {
    for _ in 0..50 {
        if studio.mounted_slug().await.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    if !studio.approval_inbox().await.is_empty() {
        return Ok(());
    }
    let prompt = {
        let m = studio.kernel.mounted.lock().await;
        m.as_ref().and_then(|m| m.ws.manifest.workspace.boot_prompt.clone())
    };
    if let Some(p) = prompt {
        let prev = studio.kernel.router.lock().await.selected().to_string();
        studio.set_model("simulated").await?;
        studio.kernel.run(&p).await?;
        studio.set_model(&prev).await?;
    }
    Ok(())
}

pub async fn dispatch(studio: &Studio, telemetry: &TelemetrySampler, cmd: &str, args: &Value) -> Result<Value> {
    let a = args;
    match cmd {
        "get_snapshot" => ok(studio.snapshot().await?),
        "get_telemetry" => ok(telemetry.sample()),
        "list_workspaces" => ok(studio.manager.list()?),
        "mount_workspace" => ok(studio.mount(&arg::<String>(a, "slug")?).await?),
        "unmount_workspace" => {
            studio.unmount().await;
            Ok(Value::Null)
        }
        "create_workspace" => {
            let clone: Option<String> = opt_arg(a, "cloneFrom")?;
            ok(studio
                .create_workspace(&arg::<String>(a, "name")?, &opt_arg::<String>(a, "description")?.unwrap_or_default(), clone.as_deref())
                .await?)
        }
        "update_workspace" => ok(studio.update_workspace(&arg::<String>(a, "name")?, &arg::<String>(a, "description")?).await?),
        "add_helper" => {
            let (def, icon) = arg::<HelperInput>(a, "helper")?.into_def();
            ok(studio.add_helper(def, &icon).await?)
        }
        "remove_helper" => ok(studio.remove_helper(&arg::<String>(a, "name")?).await?),
        "connect_mcp_app" => ok(studio.connect_mcp_app(arg::<AppConfig>(a, "app")?).await?),
        "disconnect_mcp_app" => ok(studio.disconnect_mcp_app(&arg::<String>(a, "name")?).await?),
        "save_playbook" => ok(studio.save_playbook(arg::<Playbook>(a, "playbook")?).await?),
        "read_memory" => ok(studio.read_memory(&arg::<String>(a, "path")?).await?),
        "edit_memory" => ok(studio
            .edit_memory(&arg::<String>(a, "name")?, &arg::<String>(a, "path")?, &arg::<String>(a, "content")?)
            .await?),
        "update_step_params" => ok(studio.update_step_params(&arg::<String>(a, "stepId")?, arg::<Value>(a, "params")?).await?),
        "run_prompt" => {
            studio.run_prompt(&arg::<String>(a, "prompt")?)?;
            Ok(Value::Null)
        }
        "cancel_run" => {
            studio.cancel();
            Ok(Value::Null)
        }
        "set_model" => {
            studio.set_model(&arg::<String>(a, "id")?).await?;
            Ok(Value::Null)
        }
        "boot_run" => {
            boot_run(studio).await?;
            Ok(Value::Null)
        }
        "list_cartridges" => ok(studio.library().await?),
        "import_repo_cartridge" => ok(studio.import_repo_cartridge(&arg::<String>(a, "url")?).await?),
        "sync_repo_cartridge" => ok(studio.sync_repo_cartridge(&arg::<String>(a, "workspaceId")?).await?),
        "cartridge_preview" => ok(studio.cartridge_preview(&arg::<String>(a, "slug")?).await?),
        "read_cartridge_config" => ok(studio.cartridge_config(&arg::<String>(a, "slug")?).await?),
        "save_cartridge_config" => ok(studio.save_cartridge_config(&arg::<String>(a, "slug")?, &arg::<String>(a, "text")?).await?),
        "export_cartridge" => {
            // On the server the file stays on the server; the UI downloads it
            // from /api/export/<slug>. Report the server path for the log.
            ok(studio.export_cartridge(&arg::<String>(a, "slug")?, None).await?)
        }
        "remove_cartridge" => {
            studio.remove_cartridge(&arg::<String>(a, "slug")?).await?;
            Ok(Value::Null)
        }
        "get_cartridge_hero_summary" => ok(studio.hero_summary(&arg::<String>(a, "workspaceId")?).await?),
        "launch_cartridge" => ok(studio.launch_cartridge(&arg::<String>(a, "workspaceId")?).await?),
        "list_cartridge_files" => ok(studio.list_cartridge_files(&arg::<String>(a, "slug")?).await?),
        "get_approval_inbox" => ok(studio.approval_inbox().await),
        "approve_deliverable" => ok(studio.approve_deliverable(&arg::<String>(a, "id")?).await?),
        "tweak_deliverable" => ok(studio.tweak_deliverable(&arg::<String>(a, "id")?, &arg::<String>(a, "feedback")?).await?),
        "redo_deliverable" => ok(studio.redo_deliverable(&arg::<String>(a, "id")?).await?),
        "get_watch_status" => ok(studio.watch_status().await?),
        "set_watch_folder" => ok(studio.set_watch_folder(arg::<bool>(a, "enabled")?).await?),
        "ingest_files" => ok(studio.ingest_files(&arg::<Vec<String>>(a, "paths")?).await?),
        "sandbox_info" => ok(studio.sandbox.info().await),
        "sandbox_list" => ok(studio.sandbox.list().await),
        "sandbox_start" => ok(studio.sandbox.start(&studio.manager, &arg::<String>(a, "slug")?).await?),
        "sandbox_extend" => ok(studio.sandbox.extend(&arg::<String>(a, "id")?, opt_arg::<u32>(a, "minutes")?.unwrap_or(15)).await?),
        "sandbox_exec" => ok(studio.sandbox.exec(&arg::<String>(a, "id")?, &arg::<String>(a, "command")?).await?),
        "sandbox_files" => ok(studio.sandbox.files(&arg::<String>(a, "id")?).await?),
        "sandbox_live_file" => {
            let id = arg::<String>(a, "id")?;
            let out = studio.sandbox.out_dir(&id).await.ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
            let path = arg::<String>(a, "path")?;
            ok(tokio::task::spawn_blocking(move || crate::agent_events::read_live(&out, &path)).await.map_err(|e| Error::Other(e.to_string()))?.map_err(Error::Other)?)
        }
        "sandbox_plan" => {
            let ws = studio.manager.load(&arg::<String>(a, "slug")?)?;
            ok(crate::sandbox::autoplay::plan(&ws.dir, ws.manifest.sandbox.as_ref()).info)
        }
        "sandbox_start_app" => ok(studio.sandbox.start_app(&arg::<String>(a, "id")?, opt_arg::<String>(a, "command")?).await?),
        "sandbox_app_status" => ok(studio.sandbox.app_status(&arg::<String>(a, "id")?).await?),
        "sandbox_coop_step" => {
            let id: String = arg(a, "id")?;
            let goal: String = arg(a, "goal")?;
            let history: Vec<crate::sandbox::coop::Turn> = opt_arg(a, "history")?.unwrap_or_default();
            let mine = opt_arg::<String>(a, "mode")?.as_deref() == Some("mine");
            let (cart, session) = studio.sandbox.coop_context(&id).await?;
            if crate::sandbox::claude_code::signed_in().await {
                return ok(crate::sandbox::coop::step_claude_code(&cart, &session, &goal, &history, mine).await?);
            }
            let (provider, fell_back) = studio.kernel.router.lock().await.route();
            if fell_back || provider.id() == "simulated" {
                ok(crate::sandbox::coop::simulated(&session, &history))
            } else {
                ok(crate::sandbox::coop::step(provider, &cart, &session, &goal, &history, mine).await?)
            }
        }
        "sandbox_finish" => ok(crate::sandbox::miner::finish(&studio.sandbox, &studio.manager, &arg::<String>(a, "id")?).await?),
        "sandbox_skill_library" => {
            let root = studio.manager.root();
            let mut v = crate::sandbox::miner::library(root);
            crate::sandbox::gateway::mark_served(root, &mut v);
            crate::sandbox::skillindex::annotate(root, &mut v);
            ok(v)
        }
        // Index time: category in SKILL.md metadata + index.json, rank and
        // labels (never a status). Real library only on an explicit call.
        "sandbox_skill_index" => {
            let (n, changed) = crate::sandbox::skillindex::write(studio.manager.root());
            ok(serde_json::json!({ "indexed": n, "skill_md_updated": changed }))
        }
        // CARTRIDGE PACKAGE: write `<lib>/packages/<slug>/` (lib: the real
        // library by default, or a shadow `.skill-library-<name>`). No model;
        // read only on the skills (never a SKILL.md, status or proof).
        "sandbox_package" => ok(crate::sandbox::miner::package::write(studio.manager.root(), &arg::<String>(a, "slug")?, opt_arg::<String>(a, "lib")?.as_deref(), crate::cartridge::now_ms())?),
        // Ranked search over proven skills (quarantined/unproven never show).
        "sandbox_skill_search" => {
            let slug = opt_arg::<String>(a, "slug")?;
            let q = opt_arg::<String>(a, "query")?.unwrap_or_default();
            let limit = opt_arg::<usize>(a, "limit")?.unwrap_or(50);
            ok(crate::sandbox::skillindex::search(studio.manager.root(), slug.as_deref(), &q, limit))
        }
        // Read only: the files in one library skill's folder, and one file's text.
        "sandbox_skill_files" => ok(crate::sandbox::miner::skill_files(studio.manager.root(), &arg::<String>(a, "name")?)?),
        "sandbox_skill_file" => ok(crate::sandbox::miner::skill_file(studio.manager.root(), &arg::<String>(a, "name")?, &arg::<String>(a, "rel")?)?),
        "sandbox_skill_fixes" => ok(crate::sandbox::miner::fixes(studio.manager.root())),
        "sandbox_skill_fix_read" => ok(crate::sandbox::miner::read_fix(studio.manager.root(), &arg::<String>(a, "id")?)?),
        "sandbox_skill_read" => ok(crate::sandbox::miner::read_skill(studio.manager.root(), &arg::<String>(a, "slug")?, &arg::<String>(a, "name")?)?),
        "sandbox_miner_attach" => ok(crate::sandbox::miner::MINER
            .attach(studio.sandbox.clone(), studio.manager.clone(), studio.kernel.clone(), arg::<String>(a, "id")?)
            .await?),
        "sandbox_skill_write" => ok(crate::sandbox::miner::write_skill(studio.manager.root(), &arg::<String>(a, "name")?, &arg::<String>(a, "md")?)?),
        // `name` re-tests one skill; `names` re-tests several, grouped by
        // cartridge, each group split across as many boxes as fit
        // (`workers` overrides). `p2: false` only runs the verify scripts.
        // `lib`: a shadow library (`.skill-library-<name>`) instead of the real one.
        "sandbox_skill_retest" => {
            let names = match opt_arg::<Vec<String>>(a, "names")? {
                Some(v) => v,
                None => vec![arg::<String>(a, "name")?],
            };
            ok(crate::sandbox::miner::MINER
                .retest_many(studio.sandbox.clone(), studio.manager.clone(), studio.kernel.clone(), names, opt_arg::<bool>(a, "p2")?.unwrap_or(true), opt_arg::<usize>(a, "workers")?, opt_arg::<String>(a, "lib")?)
                .await?)
        }
        "sandbox_skill_delete" => {
            crate::sandbox::miner::delete_skill(studio.manager.root(), &arg::<String>(a, "name")?)?;
            ok(crate::sandbox::miner::library(studio.manager.root()))
        }
        "sandbox_skill_prove" => ok(crate::sandbox::miner::MINER
            .prove(studio.sandbox.clone(), studio.manager.clone(), studio.kernel.clone(), arg::<String>(a, "slug")?, opt_arg::<bool>(a, "p2")?.unwrap_or(true), opt_arg::<usize>(a, "workers")?)
            .await?),
        "sandbox_coverage" => {
            let root = studio.manager.root();
            let c = crate::sandbox::coverage::compute(root, &arg::<String>(a, "slug")?);
            // Never into the real library while a REPLAY runs in a shadow one.
            crate::sandbox::coverage::save_view_report(root, &c, crate::sandbox::miner::MINER.shadow_job_live());
            ok(c)
        }
        "sandbox_coverage_all" => ok(crate::sandbox::coverage::all(studio.manager.root())),
        "sandbox_coverage_scan" => ok(crate::sandbox::miner::MINER
            .coverage(studio.sandbox.clone(), studio.manager.clone(), studio.kernel.clone(), arg::<String>(a, "slug")?)
            .await?),
        // REPLAY: mine from zero into a shadow library (`lib`, default
        // .skill-library-bench) and run the mastery passes there.
        "sandbox_miner_replay" => {
            let mut o = crate::sandbox::miner::ReplayOpts::default();
            if let Some(v) = opt_arg::<String>(a, "lib")? {
                o.lib = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "from_zero")? {
                o.from_zero = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "mine")? {
                o.mine = v;
            }
            if let Some(v) = opt_arg::<usize>(a, "passes")? {
                // passes 0 only for a probe-only run (D0: probe, score, stop).
                o.passes = if v == 0 && opt_arg::<bool>(a, "probe")?.unwrap_or(false) { 0 } else { v.clamp(1, 20) };
            }
            if let Some(v) = opt_arg::<f64>(a, "min_gain")? {
                o.min_gain = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "p2")? {
                o.p2 = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "real_surface")? {
                o.real_surface = v;
            }
            if let Some(v) = opt_arg::<usize>(a, "wet_steps")? {
                o.wet_steps = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "v2")? {
                o.v2 = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "compile_only")? {
                o.compile_only = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "wait_reset")? {
                o.wait_reset = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "lean")? {
                o.lean = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "tools")? {
                o.tools = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "measure")? {
                o.measure = v;
            }
            if let Some(v) = opt_arg::<usize>(a, "wet_batches")? {
                o.wet_batches = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "gap_loop")? {
                o.gap_loop = v;
            }
            if let Some(v) = opt_arg::<usize>(a, "gap_veins_per_pass")? {
                o.gap_veins_per_pass = v.clamp(1, 200);
            }
            if let Some(v) = opt_arg::<bool>(a, "seed_from_real")? {
                o.seed_from_real = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "probe")? {
                o.probe = v;
            }
            if let Some(v) = opt_arg::<usize>(a, "probe_every")? {
                o.probe_every = v.min(20);
            }
            if let Some(v) = opt_arg::<Vec<String>>(a, "unreachable_ignore")? {
                o.unreachable_ignore = v.into_iter().map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty() && w.len() <= 40).take(20).collect();
            }
            if let Some(v) = opt_arg::<bool>(a, "proven_scripts")? {
                o.proven_scripts = v;
            }
            // TEMPORARY: the shared-flag sweep (remove with it).
            if let Some(v) = opt_arg::<bool>(a, "shared_flag_sweep")? {
                o.shared_flag_sweep = v;
            }
            if let Some(v) = opt_arg::<f64>(a, "shared_flag_share")? {
                o.shared_flag_share = if v.is_finite() { v.clamp(0.1, 1.0) } else { o.shared_flag_share };
            }
            if let Some(v) = opt_arg::<usize>(a, "gap_chunk")? {
                o.gap_chunk = v.min(200);
            }
            if let Some(v) = opt_arg::<u32>(a, "gap_max_tries")? {
                o.gap_max_tries = v.clamp(1, 10);
            }
            if let Some(v) = opt_arg::<bool>(a, "gap_lean_prompt")? {
                o.gap_lean_prompt = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "bad_reply_nudge")? {
                o.bad_reply_nudge = v;
            }
            if let Some(v) = opt_arg::<usize>(a, "gap_batch")? {
                o.gap_batch = v.min(12);
            }
            if let Some(v) = opt_arg::<bool>(a, "gap_backfill")? {
                o.gap_backfill = v;
            }
            if let Some(v) = opt_arg::<bool>(a, "intent_loop")? {
                o.intent_loop = v;
            }
            if let Some(v) = opt_arg::<usize>(a, "intent_turns")? {
                o.intent_turns = v.clamp(3, 40);
            }
            if let Some(v) = opt_arg::<u64>(a, "intent_budget_tokens")? {
                o.intent_budget_tokens = v;
            }
            if let Some(v) = opt_arg::<u64>(a, "intent_budget_turns")? {
                o.intent_budget_turns = v;
            }
            if let Some(v) = opt_arg::<u64>(a, "intent_reserve_pct")? {
                o.intent_reserve_pct = v.clamp(5, 80);
            }
            // Model backend (claude | openrouter); absent: Claude, unchanged.
            o.openrouter = or_cfg_arg(a)?;
            o.workers = opt_arg::<usize>(a, "workers")?;
            ok(crate::sandbox::miner::MINER
                .replay_start(studio.sandbox.clone(), studio.manager.clone(), studio.kernel.clone(), arg::<String>(a, "slug")?, o)
                .await?)
        }
        "sandbox_miner_status" => ok(crate::sandbox::miner::MINER.status().await),
        "sandbox_miner_stop" => {
            crate::sandbox::miner::MINER.stop();
            ok(crate::sandbox::miner::MINER.status().await)
        }
        "sandbox_miner_start" => {
            let backend = or_cfg_arg(a)?;
            ok(crate::sandbox::miner::MINER
                .start_with(studio.sandbox.clone(), studio.manager.clone(), studio.kernel.clone(), arg::<Vec<String>>(a, "slugs")?, opt_arg::<usize>(a, "cap")?.unwrap_or(5), backend)
                .await?)
        }
        "gateway_status" => ok(crate::sandbox::gateway::status(&studio.manager)),
        "gateway_set" => {
            let slug: String = arg(a, "slug")?;
            let on: bool = arg(a, "enabled")?;
            let root = studio.manager.root();
            let known = studio.manager.load(&slug).is_ok() || crate::sandbox::miner::library(root).iter().any(|k| k.slug == slug);
            if on && !known {
                return Err(Error::Other(format!("no cartridge `{slug}` in the console")));
            }
            crate::sandbox::gateway::set_enabled(root, &slug, on)?;
            ok(crate::sandbox::gateway::status(&studio.manager))
        }
        "gateway_tools" => ok(crate::sandbox::gateway::tools(studio.manager.root(), &arg::<String>(a, "slug")?)),
        "gateway_prompts" => ok(crate::sandbox::gateway::prompts(studio.manager.root(), &arg::<String>(a, "slug")?)),
        "gateway_log" => ok(crate::sandbox::gateway::read_log(studio.manager.root(), opt_arg::<usize>(a, "limit")?.unwrap_or(50).min(1000))),
        "claude_status" => ok(crate::sandbox::claude_code::status().await),
        "sandbox_eject" => ok(studio.sandbox.eject(&arg::<String>(a, "id")?, opt_arg::<bool>(a, "save")?.unwrap_or(true), "ejected").await?),
        "host_keys_status" => ok(crate::secrets::HOST_KEYS.iter().map(|v| crate::secrets::host_key_status(v)).collect::<Vec<_>>()),
        other => Err(Error::Other(format!("unknown command `{other}`"))),
    }
}

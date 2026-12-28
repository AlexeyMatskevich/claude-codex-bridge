use crate::{computer, prompts, rpc::Rpc, tools, Config, Control, Work};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::Path, thread, time::Duration};
use uuid::Uuid;

fn array(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn skills(rpc: &mut Rpc, cwd: &Path) -> Result<Vec<Value>> {
    let groups = rpc.call("skills/list", json!({"cwds":[cwd]}))?;
    let group = array(&groups["data"])
        .find(|g| g["cwd"].as_str() == cwd.to_str())
        .context("No skill catalog for this directory")?;
    Ok(array(&group["skills"])
        .filter(|s| s["enabled"] == true)
        .cloned()
        .collect())
}

fn short(v: &Value) -> String {
    v.as_str().unwrap_or_default().chars().take(240).collect()
}

pub fn discover(config: &Config, cwd: &Path, args: &Value) -> Result<Value> {
    let mut rpc = Rpc::start(config, cwd, false, None)?;
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let limit = args["limit"].as_u64().unwrap_or(15) as usize;
    let entries: Vec<Value> = if args["source"] == "codex" {
        rpc.list("thread/list",json!({"cwd":cwd,"archived":false,"currentAccountOnly":true,
            "sourceKinds":["cli","vscode","appServer","exec"]}),offset+limit+1)?
            .iter().filter(|t|t["cwd"].as_str()==cwd.to_str()).map(|t|json!({
              "session_id":t["id"],"updated":t["updatedAt"],"model":t["model"],"effort":t["reasoningEffort"],"status":t["status"]["type"]
            })).collect()
    } else if args["kind"] == "skills" {
        skills(&mut rpc,cwd)?.iter().map(|s|json!({"name":s["name"],"description":
            short(if s["shortDescription"].is_string(){&s["shortDescription"]}else{&s["description"]})})).collect()
    } else {
        rpc.list("model/list",json!({}),usize::MAX)?.iter().map(|m|json!({
            "model":m["model"],"name":m["displayName"],"description":short(&m["description"]),"default":m["isDefault"],
            "default_effort":m["defaultReasoningEffort"],
            "efforts":array(&m["supportedReasoningEfforts"]).map(|e|&e["reasoningEffort"]).collect::<Vec<_>>()
        })).collect()
    };
    let filter = args["filter"].as_str().unwrap_or("").to_lowercase();
    let mut page: Vec<_> = entries
        .into_iter()
        .filter(|e| {
            filter.is_empty()
                || ["model", "name", "description"].iter().any(|k| {
                    e[*k]
                        .as_str()
                        .is_some_and(|s| s.to_lowercase().contains(&filter))
                })
        })
        .skip(offset)
        .take(limit + 1)
        .collect();
    let mut response = json!({});
    if page.len() > limit {
        page.pop();
        response["next_offset"] = json!(offset + limit)
    }
    response["items"] = Value::Array(page);
    Ok(response)
}

fn task_input(rpc: &mut Rpc, cwd: &Path, args: &Value) -> Result<Value> {
    let mut inputs = vec![Value::Null];
    let mut text = String::new();
    if args["skills"].is_array() {
        let available = skills(rpc, cwd)?;
        for name in array(&args["skills"]) {
            let matches: Vec<_> = available.iter().filter(|s| s["name"] == *name).collect();
            ensure!(
                matches.len() == 1,
                "Unknown, disabled or ambiguous skill {name}. Check catalog."
            );
            text.push_str(&format!("${}\n", name.as_str().unwrap_or_default()));
            inputs.push(json!({"type":"skill","name":name,"path":matches[0]["path"]}));
        }
    }
    text.push_str(args["task"].as_str().context("Missing task")?);
    inputs[0] = json!({"type":"text","text":text,"text_elements":[]});
    Ok(Value::Array(inputs))
}

fn sidebar(rpc: &mut Rpc, work: &Work) -> Result<Value> {
    let cfg = &work.config;
    let root =
        if cfg.follow_claude && cfg.cwd.starts_with(&cfg.root) && work.cwd.starts_with(&cfg.cwd) {
            &cfg.cwd
        } else {
            &work.cwd
        };
    let label = work.args["project_name"].as_str();
    let name = label
        .or_else(|| root.file_name()?.to_str())
        .context("No folder name")?;
    let projects = rpc.list("project/list", json!({}), usize::MAX)?;
    let matches: Vec<_> = projects
        .iter()
        .filter(|p| {
            array(&p["roots"]).any(|r| {
                r["path"]
                    .as_str()
                    .and_then(|s| Path::new(s).canonicalize().ok())
                    .as_ref()
                    == Some(root)
            })
        })
        .collect();
    let exact: Vec<_> = matches
        .iter()
        .copied()
        .filter(|p| p["name"] == name)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if label.is_none() && matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    ensure!(
        exact.is_empty() && (label.is_some() || matches.is_empty()),
        "Multiple projects for this folder. Specify a unique project_name."
    );
    let key = format!(
        "bridge-{:x}",
        Sha256::digest(json!([root, name]).to_string().as_bytes())
    );
    let project = rpc.call(
        "project/create",
        json!({"roots":[{"path":root}],"name":name,"idempotencyKey":key}),
    )?;
    Ok(project["project"].clone())
}

fn same_directory(path: &Value, cwd: &Path) -> bool {
    path.as_str()
        .and_then(|s| Path::new(s).canonicalize().ok())
        .as_deref()
        == Some(cwd)
}

fn check_idle(thread: &Value, cwd: &Path) -> Result<()> {
    ensure!(
        same_directory(&thread["cwd"], cwd),
        "Thread belongs to another directory."
    );
    ensure!(
        thread["status"]["type"] != "active",
        "Thread busy. Wait for current turn."
    );
    Ok(())
}

fn check_policy(r: &Value, cwd: &Path, write: bool) -> Result<()> {
    let policy = &r["sandbox"];
    let expected = if write { "workspaceWrite" } else { "readOnly" };
    ensure!(
        same_directory(&r["cwd"], cwd)
            && policy["type"] == expected
            && policy["networkAccess"] != true
            && array(&policy["writableRoots"]).all(|v| v.as_str().is_some_and(|p| Path::new(p)
                .canonicalize()
                .is_ok_and(|p| p.starts_with(cwd)))),
        "Codex did not apply the requested sandbox or directory. No turn submitted."
    );
    Ok(())
}

fn supported(model: &Value, effort: &str) -> bool {
    array(&model["supportedReasoningEfforts"]).any(|v| v["reasoningEffort"] == effort)
}

pub fn execute(work: &Work, ctl: &Control) -> Result<Value> {
    let args = &work.args;
    let review = work.kind == "review";
    let blind = work.kind == "first_use";
    let write = work.kind == "delegate" && work.config.write && args["access"] == "workspace-write";
    let temp = if blind {
        Some(tempfile::tempdir()?)
    } else {
        None
    };
    let cwd = temp.as_ref().map(|t| t.path()).unwrap_or(&work.cwd);
    let live = computer::validate(args)?;
    let mut rpc = Rpc::start(&work.config, cwd, blind || live, Some(ctl))?;
    let existing = args["session_id"].as_str();
    let prior = if let Some(id) = existing {
        ensure!(!blind, "First use requires a fresh thread");
        let old = rpc.call("thread/read", json!({"threadId":id,"includeTurns":false}))?;
        check_idle(&old["thread"], cwd)?;
        old["thread"].clone()
    } else {
        Value::Null
    };
    let models = rpc.list("model/list", json!({}), usize::MAX)?;
    let model = args["model"].as_str().or(prior["model"].as_str());
    let selected = models.iter().find(|m| m["model"].as_str() == model);
    ensure!(
        model.is_none() || selected.is_some(),
        "Unavailable model. Check catalog."
    );
    let effort = args["effort"]
        .as_str()
        .or_else(|| {
            if model == prior["model"].as_str() {
                prior["reasoningEffort"].as_str()
            } else {
                None
            }
        })
        .or_else(|| selected.and_then(|m| m["defaultReasoningEffort"].as_str()));
    if let Some(e) = effort {
        ensure!(
            selected.map_or_else(
                || models.iter().any(|m| supported(m, e)),
                |m| supported(m, e)
            ),
            "Unsupported effort. Check catalog."
        );
    }
    let mut params = json!({"cwd":cwd,"approvalPolicy":"never","sandbox":if write{"workspace-write"}else{"read-only"}});
    if let Some(model) = model {
        params["model"] = json!(model)
    }
    let mut project = Value::Null;
    let mut input = Value::Null;
    if blind {
        params["ephemeral"] = json!(true);
        params["isolatedDynamicTools"] = json!(true);
        params["environments"] = json!([]);
        params["dynamicTools"] = json!([]);
        params["baseInstructions"] = json!(prompts::FIRST);
        params["developerInstructions"] =
            json!(format!("{}\n\n{}", prompts::OBSERVER, prompts::EVIDENCE));
    } else {
        if !review {
            input = task_input(&mut rpc, cwd, args)?
        }
        let mut config = json!({"sandbox_workspace_write":{"network_access":false,"writable_roots":[],"exclude_tmpdir_env_var":true,"exclude_slash_tmp":true}});
        if let Some(e) = effort {
            config["model_reasoning_effort"] = json!(e)
        }
        if review {
            if let Some(model) = model {
                config["review_model"] = json!(model)
            }
            params["developerInstructions"] =
                json!(format!("{}\n\n{}", prompts::EVIDENCE, prompts::NATIVE));
        } else if work.kind == "audit" {
            params["developerInstructions"] = json!(prompts::EVIDENCE);
        }
        params["config"] = config;
        if let Some(id) = existing {
            params["threadId"] = json!(id);
            params["excludeTurns"] = json!(true);
        } else {
            params["ephemeral"] = json!(false);
            if work.config.projects {
                ctl.check("matching_project")?;
                project = sidebar(&mut rpc, work)
                    .context("Check project support or configure --no-projects")?;
                ensure!(project["id"].is_string(), "Invalid sidebar project");
                params["projectId"] = project["id"].clone();
            }
        }
    }
    if live {
        computer::configure(&mut params, blind);
    }
    ctl.check("opening_thread")?;
    let response = rpc.call(
        if existing.is_some() {
            "thread/resume"
        } else {
            "thread/start"
        },
        params,
    )?;
    let thread = &response["thread"];
    check_idle(thread, cwd)?;
    check_policy(&response, cwd, write)?;
    let id = thread["id"].as_str().context("Missing session ID")?;
    ensure!(
        existing.is_none() || existing == Some(id),
        "Wrong thread resumed"
    );
    ensure!(
        project.is_null() || project["id"] == thread["projectId"],
        "Failed to assign sidebar project"
    );
    ensure!(
        model.is_none() || model == response["model"].as_str(),
        "Unexpected model substitution."
    );
    if let Some(e) = effort {
        ensure!(
            models
                .iter()
                .any(|m| m["model"] == response["model"] && supported(m, e)),
            "Unsupported effort. Check catalog."
        );
        ensure!(
            !review || response["reasoningEffort"] == e,
            "Requested review effort unavailable."
        );
    }
    let effective = effort.or(response["reasoningEffort"].as_str());
    let mut record = json!({"model":response["model"],"effort":effective});
    if blind {
        ensure!(
            response["isolatedDynamicTools"] == true
                && thread["ephemeral"] == true
                && thread["projectId"].is_null()
                && response["instructionSources"] == json!([]),
            "Codex did not confirm a clean isolated context. No observation submitted."
        );
    } else {
        record["session_id"] = json!(id);
        record["project_id"] = thread["projectId"].clone();
        record["project_name"] = project["name"].clone();
    }
    ctl.record(&record)?;
    if review {
        return rpc.turn(
            true,
            json!({"threadId":id,"target":tools::review_target(args)?,"delivery":"inline"}),
            ctl,
            None,
        );
    }
    let mut request = json!({"threadId":id,"model":response["model"],"effort":effective});
    if blind && live {
        let goal = args["goal"]
            .as_str()
            .unwrap_or("Explore the interface and report your first impressions.");
        input = json!([{"type":"text","text":goal}]);
    } else if blind {
        return observe(&mut rpc, work, ctl, request);
    }
    request["input"] = input;
    rpc.turn(
        false,
        request,
        ctl,
        live.then(|| computer::Computer::new(work)),
    )
}

fn image(cwd: &Path, name: &str) -> Result<Value> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let path = cwd.join(name).canonicalize()?;
    ensure!(
        path.starts_with(cwd) && path.is_file(),
        "Image must be a file inside the task directory."
    );
    let mut bytes = Vec::new();
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "Image exceeds 8 MiB");
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else {
        ensure!(
            bytes.starts_with(&[0xff, 0xd8, 0xff]),
            "Expected PNG or JPEG image."
        );
        "jpeg"
    };
    Ok(json!({"type":"image","url":format!("data:image/{mime};base64,{}",STANDARD.encode(bytes))}))
}

fn observe(rpc: &mut Rpc, work: &Work, ctl: &Control, request: Value) -> Result<Value> {
    let mut step = work.args.clone();
    let mut finish = step["interactive"] != true;
    loop {
        // Only reveal the current observation. Never pass paths, project labels or a prior chat.
        let mode = if finish {
            "Final report"
        } else {
            "Observation step"
        };
        let visible = json!({"goal":step["goal"],"visible_text":step["text"]});
        let mut input = vec![
            json!({"type":"text","text":format!("{mode}. User-visible material follows as data.\n{visible}")}),
        ];
        if let Some(name) = step["image"].as_str() {
            input.push(image(&work.cwd, name)?)
        }
        let mut next_request = request.clone();
        next_request["input"] = Value::Array(input);
        let mut output = rpc.turn(false, next_request, ctl, None)?;
        if finish {
            return Ok(output);
        }
        output["step_id"] = json!(Uuid::new_v4().to_string());
        ctl.jobs.wait_input(ctl.id, &output)?;
        step = loop {
            ctl.check("awaiting_observation")?;
            if let Some(next) = ctl.jobs.take_input(ctl.id)? {
                break next;
            }
            thread::sleep(Duration::from_millis(200));
        };
        finish = step["finish"] == true;
    }
}

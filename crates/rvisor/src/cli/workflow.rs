use rvisor_sdk::{
    CreateWorkflowRequest, PatchWorkflowRequest, RecordWorkflowStepRequest,
    StartWorkflowRunRequest, WorkflowDefinition, WorkflowRun, WorkflowRunStatus,
    WorkflowStepStatus, job_runtime_str, job_tier_str, parse_job_runtime, parse_job_tier,
};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_u32, parse_u64, try_consume_global,
};
use super::duration::parse_duration_ms;
use super::help::print_subcommand_help;

pub(crate) fn cmd_workflow(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("workflow");
        return Ok(EXIT_USAGE);
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("workflow");
            Ok(EXIT_OK)
        }
        "create" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut description: Option<String> = None;
            let mut entry_function: Option<String> = None;
            let mut steps: Vec<String> = Vec::new();
            let mut max_retries: Option<u32> = None;
            let mut timeout_ms: Option<u64> = None;
            let mut enabled: Option<bool> = None;
            let mut tier = None;
            let mut runtime = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--description" => {
                        description = Some(next_value(rest, &mut i, "--description")?);
                    }
                    "--entry-function" => {
                        entry_function = Some(next_value(rest, &mut i, "--entry-function")?);
                    }
                    "--step" => {
                        steps.push(next_value(rest, &mut i, "--step")?);
                    }
                    "--max-retries" => {
                        let raw = next_value(rest, &mut i, "--max-retries")?;
                        max_retries = Some(parse_u32(&raw, "--max-retries")?);
                    }
                    "--timeout" => {
                        let raw = next_value(rest, &mut i, "--timeout")?;
                        timeout_ms = Some(parse_duration_ms(&raw, "--timeout")?);
                    }
                    "--enabled" => {
                        if enabled == Some(false) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        enabled = Some(true);
                    }
                    "--disabled" => {
                        if enabled == Some(true) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        enabled = Some(false);
                    }
                    "--tier" => {
                        let raw = next_value(rest, &mut i, "--tier")?;
                        tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
                    }
                    "--runtime" => {
                        let raw = next_value(rest, &mut i, "--runtime")?;
                        let parsed = parse_job_runtime(&raw).map_err(CliExit::from_sdk)?;
                        if parsed == rvisor_sdk::JobRuntime::Vivid {
                            return Err(CliExit::usage(
                                "runtime `vivid` is not supported for workflows: expected `rvisor` or `bare`",
                            ));
                        }
                        runtime = Some(parsed);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow create`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow create` requires <NAME>"))?;
            let mut req = CreateWorkflowRequest::new(name);
            req.tenant_id = tenant_id;
            req.description = description;
            req.entry_function = entry_function;
            req.steps = steps;
            req.max_retries = max_retries;
            req.timeout_ms = timeout_ms;
            req.enabled = enabled;
            req.tier = tier;
            req.runtime = runtime;
            let client = global.build_client()?;
            let def = client.create_workflow(&req).map_err(CliExit::from_sdk)?;
            print_workflow_def(&def, global.json);
            Ok(EXIT_OK)
        }
        "get" | "inspect" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow get`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow get` requires <NAME>"))?;
            let client = global.build_client()?;
            let def = client
                .get_workflow(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_workflow_def(&def, global.json);
            Ok(EXIT_OK)
        }
        "ls" | "list" => {
            let mut tenant_id: Option<u64> = None;
            let mut internal = false;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--internal" => internal = true,
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow ls`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let client = global.build_client()?;
            let resp = if internal {
                client
                    .admin()
                    .list_internal_workflows(tenant_id)
                    .map_err(CliExit::from_sdk)?
            } else {
                client
                    .list_workflows(tenant_id)
                    .map_err(CliExit::from_sdk)?
            };
            if global.json {
                println!("{}", resp.to_json_string());
            } else if resp.workflows.is_empty() {
                println!("(no workflows)");
            } else {
                println!(
                    "{:<24} {:<10} {:<10} {:<8} {:<8} {:<6}",
                    "NAME", "TENANT", "TIER", "RUNTIME", "ENABLED", "STEPS"
                );
                for wf in &resp.workflows {
                    println!(
                        "{:<24} {:<10} {:<10} {:<8} {:<8} {:<6}",
                        wf.name,
                        wf.tenant_id,
                        job_tier_str(wf.tier),
                        job_runtime_str(wf.runtime),
                        wf.enabled,
                        wf.steps.len()
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "update" | "patch" => {
            let mut name: Option<String> = None;
            let mut req = PatchWorkflowRequest::new();
            let mut set_desc = false;
            let mut clear_desc = false;
            let mut set_entry = false;
            let mut clear_entry = false;
            let mut steps: Vec<String> = Vec::new();
            let mut has_steps = false;
            let mut clear_steps = false;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        req.tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--description" => {
                        if clear_desc {
                            return Err(CliExit::usage(
                                "cannot pass both `--description` and `--clear-description`",
                            ));
                        }
                        set_desc = true;
                        req.description = Some(Some(next_value(rest, &mut i, "--description")?));
                    }
                    "--clear-description" => {
                        if set_desc {
                            return Err(CliExit::usage(
                                "cannot pass both `--description` and `--clear-description`",
                            ));
                        }
                        clear_desc = true;
                        req.description = Some(None);
                    }
                    "--entry-function" => {
                        if clear_entry {
                            return Err(CliExit::usage(
                                "cannot pass both `--entry-function` and `--clear-entry-function`",
                            ));
                        }
                        set_entry = true;
                        req.entry_function =
                            Some(Some(next_value(rest, &mut i, "--entry-function")?));
                    }
                    "--clear-entry-function" => {
                        if set_entry {
                            return Err(CliExit::usage(
                                "cannot pass both `--entry-function` and `--clear-entry-function`",
                            ));
                        }
                        clear_entry = true;
                        req.entry_function = Some(None);
                    }
                    "--step" => {
                        if clear_steps {
                            return Err(CliExit::usage(
                                "cannot pass both `--step` and `--clear-steps`",
                            ));
                        }
                        has_steps = true;
                        steps.push(next_value(rest, &mut i, "--step")?);
                    }
                    "--clear-steps" => {
                        if has_steps {
                            return Err(CliExit::usage(
                                "cannot pass both `--step` and `--clear-steps`",
                            ));
                        }
                        clear_steps = true;
                    }
                    "--max-retries" => {
                        let raw = next_value(rest, &mut i, "--max-retries")?;
                        req.max_retries = Some(parse_u32(&raw, "--max-retries")?);
                    }
                    "--timeout" => {
                        let raw = next_value(rest, &mut i, "--timeout")?;
                        req.timeout_ms = Some(parse_duration_ms(&raw, "--timeout")?);
                    }
                    "--enabled" => {
                        if req.enabled == Some(false) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        req.enabled = Some(true);
                    }
                    "--disabled" => {
                        if req.enabled == Some(true) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        req.enabled = Some(false);
                    }
                    "--tier" => {
                        let raw = next_value(rest, &mut i, "--tier")?;
                        req.tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
                    }
                    "--runtime" => {
                        let raw = next_value(rest, &mut i, "--runtime")?;
                        let parsed = parse_job_runtime(&raw).map_err(CliExit::from_sdk)?;
                        if parsed == rvisor_sdk::JobRuntime::Vivid {
                            return Err(CliExit::usage(
                                "runtime `vivid` is not supported for workflows: expected `rvisor` or `bare`",
                            ));
                        }
                        req.runtime = Some(parsed);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow update`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            if has_steps {
                req.steps = Some(steps);
            } else if clear_steps {
                req.steps = Some(Vec::new());
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow update` requires <NAME>"))?;
            let client = global.build_client()?;
            let def = client
                .patch_workflow(&name, &req)
                .map_err(CliExit::from_sdk)?;
            print_workflow_def(&def, global.json);
            Ok(EXIT_OK)
        }
        "delete" | "rm" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow delete`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow delete` requires <NAME>"))?;
            let client = global.build_client()?;
            let resp = client
                .delete_workflow(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!(
                    "deleted workflow {} (tenant={}, cancelled_runs={})",
                    resp.name, resp.tenant_id, resp.cancelled_runs
                );
            }
            Ok(EXIT_OK)
        }
        "run" | "start" => {
            let mut name: Option<String> = None;
            let mut req = StartWorkflowRunRequest::new();
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        req.tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--idempotency-key" => {
                        req.idempotency_key = Some(next_value(rest, &mut i, "--idempotency-key")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow run`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow run` requires <NAME>"))?;
            let client = global.build_client()?;
            let run = client
                .start_workflow_run(&name, &req)
                .map_err(CliExit::from_sdk)?;
            print_workflow_run(&run, global.json);
            Ok(EXIT_OK)
        }
        "runs" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut status_filter: Option<WorkflowRunStatus> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--status" => {
                        let raw = next_value(rest, &mut i, "--status")?;
                        status_filter = Some(
                            raw.parse::<WorkflowRunStatus>()
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow runs`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow runs` requires <NAME>"))?;
            let client = global.build_client()?;
            let mut resp = client
                .list_workflow_runs(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if let Some(st) = status_filter {
                resp.runs.retain(|r| r.status == st);
                resp.count = resp.runs.len() as u64;
            }
            if global.json {
                println!("{}", resp.to_json_string());
            } else if resp.runs.is_empty() {
                println!("(no workflow runs)");
            } else {
                println!(
                    "{:<24} {:<12} {:<6} {:<6}",
                    "RUN_ID", "STATUS", "GEN", "STEPS"
                );
                for run in &resp.runs {
                    println!(
                        "{:<24} {:<12} {:<6} {:<6}",
                        run.run_id,
                        run.status.as_str(),
                        run.workflow_generation,
                        run.steps.len()
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "run-get" => {
            let mut name: Option<String> = None;
            let mut run_id: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    arg if !arg.starts_with('-') && run_id.is_none() => {
                        run_id = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow run-get`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name =
                name.ok_or_else(|| CliExit::usage("`workflow run-get` requires <NAME> <RUN_ID>"))?;
            let run_id = run_id
                .ok_or_else(|| CliExit::usage("`workflow run-get` requires <NAME> <RUN_ID>"))?;
            let client = global.build_client()?;
            let run = client
                .get_workflow_run(&name, &run_id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_workflow_run(&run, global.json);
            Ok(EXIT_OK)
        }
        "run-cancel" => {
            let mut name: Option<String> = None;
            let mut run_id: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    arg if !arg.starts_with('-') && run_id.is_none() => {
                        run_id = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow run-cancel`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name
                .ok_or_else(|| CliExit::usage("`workflow run-cancel` requires <NAME> <RUN_ID>"))?;
            let run_id = run_id
                .ok_or_else(|| CliExit::usage("`workflow run-cancel` requires <NAME> <RUN_ID>"))?;
            let client = global.build_client()?;
            let run = client
                .cancel_workflow_run(&name, &run_id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_workflow_run(&run, global.json);
            Ok(EXIT_OK)
        }
        "step" => {
            let mut name: Option<String> = None;
            let mut run_id: Option<String> = None;
            let mut step_key: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut status: Option<WorkflowStepStatus> = None;
            let mut output_digest: Option<String> = None;
            let mut error_msg: Option<String> = None;
            let mut attempt: Option<u32> = None;
            let mut complete_run: Option<WorkflowRunStatus> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--status" => {
                        let raw = next_value(rest, &mut i, "--status")?;
                        status = Some(
                            raw.parse::<WorkflowStepStatus>()
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    "--output-digest" => {
                        output_digest = Some(next_value(rest, &mut i, "--output-digest")?);
                    }
                    "--error" => {
                        error_msg = Some(next_value(rest, &mut i, "--error")?);
                    }
                    "--attempt" => {
                        let raw = next_value(rest, &mut i, "--attempt")?;
                        attempt = Some(parse_u32(&raw, "--attempt")?);
                    }
                    "--complete-run" => {
                        let raw = next_value(rest, &mut i, "--complete-run")?;
                        complete_run = Some(
                            raw.parse::<WorkflowRunStatus>()
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    arg if !arg.starts_with('-') && run_id.is_none() => {
                        run_id = Some(arg.to_owned());
                    }
                    arg if !arg.starts_with('-') && step_key.is_none() => {
                        step_key = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow step`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| {
                CliExit::usage("`workflow step` requires <NAME> <RUN_ID> <STEP_KEY> --status <S>")
            })?;
            let run_id = run_id.ok_or_else(|| {
                CliExit::usage("`workflow step` requires <NAME> <RUN_ID> <STEP_KEY> --status <S>")
            })?;
            let step_key = step_key.ok_or_else(|| {
                CliExit::usage("`workflow step` requires <NAME> <RUN_ID> <STEP_KEY> --status <S>")
            })?;
            let status = status.ok_or_else(|| {
                CliExit::usage(
                    "`workflow step` requires --status <pending|running|succeeded|failed>",
                )
            })?;
            let mut req = RecordWorkflowStepRequest::new(status);
            req.tenant_id = tenant_id;
            req.output_digest = output_digest;
            req.error = error_msg;
            req.attempt = attempt;
            req.complete_run = complete_run;
            let client = global.build_client()?;
            let resp = client
                .record_workflow_step(&name, &run_id, &step_key, &req)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else if let Some(job_id) = resp.step.job_id {
                println!(
                    "step {} attempt={} status={} job_id={} run={} run_status={}",
                    resp.step.step_key,
                    resp.step.attempt,
                    resp.step.status.as_str(),
                    job_id,
                    resp.run_id,
                    resp.run_status.as_str()
                );
            } else {
                println!(
                    "step {} attempt={} status={} run={} run_status={}",
                    resp.step.step_key,
                    resp.step.attempt,
                    resp.step.status.as_str(),
                    resp.run_id,
                    resp.run_status.as_str()
                );
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `workflow` subcommand `{other}` (expected `create`, `get`, `ls`, `update`, `delete`, `run`, `runs`, `run-get`, `run-cancel`, or `step`)"
        ))),
    }
}

fn print_workflow_def(def: &WorkflowDefinition, json: bool) {
    if json {
        println!("{}", def.to_json_string());
    } else {
        println!(
            "workflow {} (tenant={}, gen={}, enabled={}, tier={}, runtime={}, retries={}, timeout_ms={})",
            def.name,
            def.tenant_id,
            def.generation,
            def.enabled,
            job_tier_str(def.tier),
            job_runtime_str(def.runtime),
            def.max_retries,
            def.timeout_ms
        );
        if let Some(ref desc) = def.description {
            println!("  description: {desc}");
        }
        if let Some(ref func) = def.entry_function {
            println!("  entry_function: {func}");
        }
        if !def.steps.is_empty() {
            println!("  steps: {}", def.steps.join(", "));
        }
    }
}

fn print_workflow_run(run: &WorkflowRun, json: bool) {
    if json {
        println!("{}", run.to_json_string());
    } else {
        println!(
            "run {} workflow={} status={} tenant={} gen={}",
            run.run_id,
            run.workflow_name,
            run.status.as_str(),
            run.tenant_id,
            run.workflow_generation
        );
        if let Some(ref idem) = run.idempotency_key {
            println!("  idempotency_key: {idem}");
        }
        if let Some(runner_job_id) = run.runner_job_id {
            println!(
                "  runner_job_id: {runner_job_id} (attempt={})",
                run.runner_attempt
            );
        }
        for step in &run.steps {
            if let Some(job_id) = step.job_id {
                println!(
                    "  step {}: attempt={} status={} job_id={job_id}",
                    step.step_key,
                    step.attempt,
                    step.status.as_str()
                );
            } else {
                println!(
                    "  step {}: attempt={} status={}",
                    step.step_key,
                    step.attempt,
                    step.status.as_str()
                );
            }
        }
    }
}

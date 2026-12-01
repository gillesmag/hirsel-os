use crate::EvalResponse;
use crate::compiler::{PackRuntime, UnitEntry, compile_to_hirsel_mod, silent_diag};
use hirsel_core_eval::Outcome;
use hirsel_core_ir::{FuncId, Module};
use hirsel_core_rt::run_stop::Execution;
use hirsel_pack::{Place, PlaceSlot};
use hirsel_rt_kernel::Context;
use hirsel_rt_kernel::process::{Config as RtConfig, MainResult};
use hirsel_rt_kernel::run_stop::EndReason;
use hirsel_rt_kernel::tasks::SchedulerProvider;
use serde_json::Value;
use std::time::Instant;

pub(crate) struct NativeRunState<'a> {
    pub(crate) entry: UnitEntry,
    pub(crate) input: &'a str,
    pub(crate) output: String,
    pub(crate) used_bytes: u64,
}

unsafe extern "C" fn native_unit_trampoline(
    context: *mut Context,
    config: *const RtConfig,
    _out: *mut MainResult,
) -> u8 {
    unsafe {
        let st = &mut *(*config).state.cast::<NativeRunState<'_>>();
        let before = (*context).available();
        let in_carrier: [usize; 3] = [st.input.as_ptr().addr(), st.input.len(), 0];
        let mut out_carrier: [usize; 3] = [0; 3];
        let failed = (st.entry.0)(context, &raw mut out_carrier, &raw const in_carrier, 0);
        let after = (*context).available();
        st.used_bytes = before.saturating_sub(after);
        if failed == 0 && out_carrier[1] > 0 && out_carrier[0] != 0 {
            let slice = std::slice::from_raw_parts(out_carrier[0] as *const u8, out_carrier[1]);
            st.output = String::from_utf8_lossy(slice).into_owned();
        }
        failed
    }
}

pub(crate) fn parse_hirsel_output(
    stdout_str: String,
    stderr_str: String,
    ok: bool,
    diagnostics: Vec<String>,
    used_bytes: u64,
    compile_ms: u64,
    run_ms: u64,
    unit_meta: Option<Value>,
) -> EvalResponse {
    let mut logs = Vec::new();
    let mut ops = Vec::new();
    let mut json_rows = Vec::<Value>::new();
    let mut ui_tree: Option<Value> = None;
    let mut state_updates = Vec::<Value>::new();
    for line in stdout_str.lines() {
        if let Some(msg) = line.strip_prefix("@HIRSEL_LOG ") {
            logs.push(msg.to_string());
        } else if let Some(op_json) = line.strip_prefix("@HIRSEL_OP ") {
            if let Ok(v) = serde_json::from_str::<Value>(op_json) {
                ops.push(v);
            }
        } else if let Some(ui_json) = line.strip_prefix("@HIRSEL_UI ") {
            if let Ok(v) = serde_json::from_str::<Value>(ui_json) {
                ui_tree = Some(v);
            }
        } else if let Some(st_json) = line.strip_prefix("@HIRSEL_STATE ") {
            if let Ok(v) = serde_json::from_str::<Value>(st_json) {
                state_updates.push(v);
            }
        } else if let Some(raw_j) = line.strip_prefix("@HIRSEL_JSON ") {
            if let Ok(v) = serde_json::from_str::<Value>(raw_j) {
                json_rows.push(v);
            } else {
                logs.push(raw_j.to_string());
            }
        } else if !line.trim().is_empty() {
            logs.push(line.to_string());
        }
    }
    let json_out = match json_rows.len() {
        0 => None,
        1 => Some(json_rows.remove(0)),
        _ => Some(Value::Array(json_rows)),
    };

    if ok {
        EvalResponse {
            ok: true,
            diagnostics: Vec::new(),
            stdout: stdout_str,
            stderr: stderr_str,
            logs,
            ops,
            json_out,
            ui_tree,
            state_updates,
            unit_meta,
            used_bytes,
            compile_ms,
            run_ms,
        }
    } else {
        EvalResponse {
            ok: false,
            diagnostics,
            stdout: stdout_str,
            stderr: stderr_str,
            logs,
            ops: Vec::new(),
            json_out: None,
            ui_tree: None,
            state_updates: Vec::new(),
            unit_meta,
            used_bytes,
            compile_ms,
            run_ms,
        }
    }
}

pub(crate) fn execute_native_place(
    pack: &mut PackRuntime<'_>,
    place: &Place<()>,
    stdin: &str,
    limit_bytes: u64,
    compile_ms: u64,
    unit_meta: Option<Value>,
) -> EvalResponse {
    let t_run = Instant::now();
    let root_limit = limit_bytes.clamp(256 * 1024, 64 * 1024 * 1024);
    let mut output = String::new();
    let mut used_bytes = 0u64;
    let runtime = &mut *pack.worker;
    let dispatched = place.dispatch(&mut pack.loader_worker, 0, |entry: UnitEntry, execution: &Execution, _| {
        let mut st = NativeRunState {
            entry,
            input: stdin,
            output: String::new(),
            used_bytes: 0,
        };
        let config = RtConfig {
            launch: std::ptr::null(),
            describe_output: None,
            root_limit,
            args: std::ptr::null(),
            args_len: 0,
            grants: std::ptr::null(),
            grants_len: 0,
            provider: std::ptr::null(),
            state: (&raw mut st).cast(),
            diagnostic: silent_diag,
            describe: None,
            scheduler: SchedulerProvider::default(),
            stop_fd: 2,
            capabilities: std::ptr::null(),
            capabilities_len: 0,
            close_grants: None,
        };
        let res = unsafe { runtime.run(execution, &config, native_unit_trampoline) };
        (res, st.output, st.used_bytes)
    });
    let run_ms = t_run.elapsed().as_millis() as u64;

    match dispatched {
        Ok(Some((Ok(0), out, used))) => {
            output = out;
            used_bytes = used;
            parse_hirsel_output(
                output,
                String::new(),
                true,
                Vec::new(),
                used_bytes,
                compile_ms,
                run_ms,
                unit_meta,
            )
        }
        Ok(Some((Ok(code), out, used))) => parse_hirsel_output(
            out,
            String::new(),
            false,
            vec![format!("native unit failed with status {code}")],
            used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Ok(Some((Err(EndReason::RunStop(stop)), out, used))) => {
            let name = String::from_utf8_lossy(stop.as_bytes()).into_owned();
            parse_hirsel_output(
                out,
                String::new(),
                false,
                vec![format!("native execution stopped: {name}")],
                used,
                compile_ms,
                run_ms,
                unit_meta,
            )
        }
        Ok(Some((Err(EndReason::HostStop), out, used))) => parse_hirsel_output(
            out,
            String::new(),
            false,
            vec!["native execution stopped: host stop".to_string()],
            used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Ok(None) => EvalResponse::err(vec!["unit slot is empty".into()], compile_ms),
        Err(e) => {
            let _ = (output, used_bytes);
            EvalResponse::err(vec![format!("native dispatch error: {e:?}")], compile_ms)
        }
    }
}

pub(crate) fn install_native_place(
    pack: &mut PackRuntime<'_>,
    joined: &Module,
    entry_fn: FuncId,
    unit_tag: &str,
    existing_slot: Option<(PlaceSlot<UnitEntry>, u64)>,
) -> Result<(PlaceSlot<UnitEntry>, Place<()>, usize), String> {
    pack.compile_seq += 1;
    let (mod_bytes, entry_id) = compile_to_hirsel_mod(joined, entry_fn, unit_tag, pack.compile_seq)?;
    let mod_len = mod_bytes.len();
    pack.loader
        .admit_module(&mod_bytes)
        .map_err(|e| format!("admit_module: {e:?}"))?;
    let image = pack
        .loader
        .image(&mod_bytes, true)
        .map_err(|e| format!("loader.image: {e:?}"))?;
    let entry = image
        .resolve::<UnitEntry>(&entry_id)
        .map_err(|e| format!("image.resolve: {e:?}"))?;
    let code = image
        .code::<UnitEntry>(&entry_id)
        .map_err(|e| format!("image.code: {e:?}"))?;
    let registered = code
        .register([entry.candidate()])
        .map_err(|e| format!("code.register: {e:?}"))?;
    let (slot, expected) = match existing_slot {
        Some((s, v)) => (s, v),
        None => (
            PlaceSlot::new(pack.loader).map_err(|e| format!("PlaceSlot::new: {e:?}"))?,
            0,
        ),
    };
    let place = slot
        .activate(expected, |_| Ok::<_, std::convert::Infallible>((registered, ())))
        .map_err(|e| format!("PlaceSlot::activate: {e:?}"))?;
    Ok((slot, place, mod_len))
}

pub(crate) fn execute_interpreted(
    joined: &Module,
    entry_fn: FuncId,
    stdin: &str,
    limit_bytes: u64,
    compile_ms: u64,
    unit_meta: Option<Value>,
) -> EvalResponse {
    let t_run = Instant::now();
    let sig_id = joined.functions[entry_fn.index()].signature;
    let param_count = joined.signatures[sig_id.index()].params.len();
    let call_args = vec![0u64; param_count];

    let report = hirsel_core_eval::run_stdio(
        joined,
        entry_fn,
        &call_args,
        limit_bytes.clamp(65_536, 64 * 1024 * 1024),
        stdin.as_bytes(),
        None,
    );
    let run_ms = t_run.elapsed().as_millis() as u64;
    let stdout_str = String::from_utf8_lossy(&report.stdout).to_string();
    let stderr_str = String::from_utf8_lossy(&report.stderr).to_string();
    match report.outcome {
        Outcome::Returned(_) => parse_hirsel_output(
            stdout_str,
            stderr_str,
            true,
            Vec::new(),
            report.used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Outcome::Failed(causes) => parse_hirsel_output(
            stdout_str,
            stderr_str,
            false,
            causes,
            report.used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Outcome::Stopped(reason) => parse_hirsel_output(
            stdout_str,
            stderr_str,
            false,
            vec![format!("execution stopped: {reason}")],
            report.used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
    }
}


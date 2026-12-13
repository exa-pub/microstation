//! `aiserver.v1.DashboardService`: profile check, privacy mode, computer registration
//! (protocol spec §1.9, §3.3). All of it is header profile B.

use grokpb::aiserver::v1 as pb;
use grokpb::connect::Code;

use crate::computer::Machine;
use crate::headers::check_profile_b;
use crate::http::{Ctx, RpcError, RpcResult};

pub fn get_me(ctx: &Ctx, _req: pb::GetMeRequest) -> RpcResult<pb::GetMeResponse> {
    let call = check_profile_b(ctx)?;
    let cfg = ctx.inner.cfg();
    Ok(pb::GetMeResponse {
        auth_id: call.user.auth_id,
        user_id: 4242,
        email: Some(cfg.email),
        first_name: Some("Station".into()),
        last_name: Some("Tester".into()),
        team_id: call.user.team_id.map(|t| t as i32),
        team_name: call.user.team_id.map(|_| "Fake Team".into()),
    })
}

pub fn get_user_privacy_mode(ctx: &Ctx, req: pb::GetUserPrivacyModeRequest) -> RpcResult<pb::GetUserPrivacyModeResponse> {
    let call = check_profile_b(ctx)?;
    if ctx.header("x-ghost-mode") == Some("false") {
        ctx.violation("privacy/ghost-mode", "GetUserPrivacyMode itself is sent with x-ghost-mode: true");
    }
    if let Some(team) = req.team_id {
        if team <= 0 || call.user.team_id != Some(i64::from(team)) {
            ctx.violation("privacy/team-id", format!("team_id {team} is not the session's selected team {:?}", call.user.team_id));
        }
    }
    Ok(pb::GetUserPrivacyModeResponse { privacy_mode: ctx.inner.cfg().privacy_mode })
}

fn valid_mode(mode: &str) -> bool {
    matches!(mode, "ask" | "always" | "never")
}

pub fn register_sand_machine(ctx: &Ctx, req: pb::RegisterSandMachineRequest) -> RpcResult<pb::RegisterSandMachineResponse> {
    let call = check_profile_b(ctx)?;
    // The request has no machine id: the checksum header is how the server learns it.
    let Some(machine_id) = call.machine_id else {
        ctx.violation("register/checksum", "RegisterSandMachine needs x-cursor-checksum ending in the machine UUID");
        return Err(RpcError::new(Code::InvalidArgument, "cannot tell which machine to register: x-cursor-checksum has no machine id"));
    };
    let cfg = ctx.inner.cfg();
    if !matches!(cfg.privacy_mode, 2..=4) {
        // ASSUMPTION: production's reaction is unknown; the client is supposed to skip this call.
        ctx.violation("register/privacy-mode", "the account's privacy mode does not allow storage; registration should be skipped");
    }
    let label_chars = req.label.chars().count();
    if req.label.trim() != req.label || label_chars == 0 || label_chars > 100 {
        ctx.violation("register/label", format!("label {:?} must be trimmed, non-empty and at most 100 code points", req.label));
    }
    if let Some(mode) = &req.local_tool_permission {
        if !valid_mode(mode) {
            ctx.violation("register/permission", format!("local_tool_permission {mode:?}, want ask, always or never"));
        }
    }
    let now = ctx.inner.now_ms();
    let mut st = ctx.inner.st();
    let machine = st.computer.machines.entry(machine_id.clone()).or_insert_with(|| Machine::new(&machine_id));
    let first = !machine.registered;
    machine.owner = call.user.auth_id;
    machine.label = req.label;
    machine.kind = req.kind;
    machine.registered = true;
    machine.removed = false;
    machine.registered_at_ms = now;
    machine.register_count += 1;
    if first {
        // Registration sets the permission only for a machine that is new to the account.
        machine.permission = req.local_tool_permission.filter(|m| valid_mode(m)).or(Some("ask".into()));
    }
    let credential_held = machine.has_valid_credential(now);
    Ok(pb::RegisterSandMachineResponse { credential: String::new(), expires_at_ms: 0, credential_held })
}

pub fn update_permission(
    ctx: &Ctx,
    req: pb::UpdateSandMachineLocalToolPermissionRequest,
) -> RpcResult<pb::UpdateSandMachineLocalToolPermissionResponse> {
    check_profile_b(ctx)?;
    if !valid_mode(&req.local_tool_permission) {
        return Err(RpcError::new(Code::InvalidArgument, format!("unknown permission {:?}", req.local_tool_permission)));
    }
    let mut st = ctx.inner.st();
    let Some(machine) = st.computer.machines.get_mut(&req.machine_id).filter(|m| m.registered && !m.removed) else {
        return Err(RpcError::new(Code::NotFound, "no such computer"));
    };
    machine.permission = Some(req.local_tool_permission);
    machine.permission_updates += 1;
    Ok(pb::UpdateSandMachineLocalToolPermissionResponse { machine: Some(machine.to_proto()) })
}

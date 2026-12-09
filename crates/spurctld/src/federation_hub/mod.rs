// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Experimental Edge API hub: the federation queue lives in this controller and
//! members (other `spurctld`s, later other kinds) dial in and claim from it.
//!
//! State is kept in memory and written as JSON to the state directory after
//! every change. It is not Raft-replicated: run the hub on a single controller.

mod store;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use spur_core::config::FederationHubConfig;
use spur_proto::edge_v0 as pb;
use spur_proto::edge_v0::edge_server::{Edge, EdgeServer};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use store::{HubError, HubState, Timeouts};

const STATE_FILE: &str = "federation_hub.json";

pub struct Hub {
    state: Mutex<HubState>,
    tokens: HashMap<String, String>,
    path: PathBuf,
    timeouts: Timeouts,
    heartbeat_secs: i32,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn secs_or(v: u64, default: u64) -> i64 {
    (if v == 0 { default } else { v } as i64) * 1000
}

fn load_tokens(path: &str) -> anyhow::Result<HashMap<String, String>> {
    let mut tokens = HashMap::new();
    for (n, line) in std::fs::read_to_string(path)?.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut f = line.split_whitespace();
        match (f.next(), f.next(), f.next()) {
            (Some(member), Some(token), None) => {
                tokens.insert(token.to_string(), member.to_string());
            }
            _ => anyhow::bail!("{path}:{}: want \"<member> <token>\"", n + 1),
        }
    }
    Ok(tokens)
}

impl Hub {
    pub fn open(cfg: &FederationHubConfig, state_dir: &Path) -> anyhow::Result<Self> {
        let tokens = load_tokens(&cfg.token_file)?;
        let path = state_dir.join(STATE_FILE);
        let state = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HubState::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            state: Mutex::new(state),
            tokens,
            path,
            timeouts: Timeouts {
                claimed_ms: secs_or(cfg.claimed_timeout_secs, 120),
                running_stale_ms: secs_or(cfg.running_stale_secs, 900),
                member_stale_ms: secs_or(cfg.member_stale_secs, 30),
            },
            heartbeat_secs: 5,
        })
    }

    fn member<T>(&self, req: &Request<T>) -> Result<String, Status> {
        let token = req
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .ok_or_else(|| Status::unauthenticated("missing member token"))?;
        self.tokens
            .get(token)
            .cloned()
            .ok_or_else(|| Status::unauthenticated("unknown member token"))
    }

    /// Runs `f` on the state and persists it when `f` succeeds and changed something.
    fn write<R>(&self, f: impl FnOnce(&mut HubState) -> Result<R, HubError>) -> Result<R, Status> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| Status::internal("hub state poisoned"))?;
        let out = f(&mut st).map_err(to_status)?;
        self.persist(&st)?;
        Ok(out)
    }

    fn read<R>(&self, f: impl FnOnce(&HubState) -> Result<R, HubError>) -> Result<R, Status> {
        let st = self
            .state
            .lock()
            .map_err(|_| Status::internal("hub state poisoned"))?;
        f(&st).map_err(to_status)
    }

    fn persist(&self, st: &HubState) -> Result<(), Status> {
        let raw = serde_json::to_vec(st).map_err(|e| Status::internal(e.to_string()))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, raw)
            .and_then(|()| std::fs::rename(&tmp, &self.path))
            .map_err(|e| Status::internal(format!("persist hub state: {e}")))
    }

    fn sweep(&self) {
        let t = self.timeouts;
        if let Err(e) = self.write(|st| Ok(st.sweep(t, now_ms()))) {
            warn!(error = %e, "federation hub: sweep failed");
        }
    }
}

fn to_status(e: HubError) -> Status {
    match e {
        HubError::NotFound(m) => Status::not_found(m),
        HubError::Lost(m) => Status::aborted(m),
        HubError::Stale(m) => Status::failed_precondition(m),
        HubError::Invalid(m) => Status::invalid_argument(m),
    }
}

#[tonic::async_trait]
impl Edge for Hub {
    async fn register(
        &self,
        req: Request<pb::RegisterRequest>,
    ) -> Result<Response<pb::RegisterResponse>, Status> {
        let m = self.member(&req)?;
        let r = req.into_inner();
        self.write(|st| {
            st.register(&m, &r, now_ms());
            Ok(())
        })?;
        info!(member = %m, "federation hub: member registered");
        Ok(Response::new(pb::RegisterResponse {
            member: m,
            heartbeat_seconds: self.heartbeat_secs,
        }))
    }

    async fn heartbeat(
        &self,
        req: Request<pb::HeartbeatRequest>,
    ) -> Result<Response<pb::HeartbeatResponse>, Status> {
        let m = self.member(&req)?;
        let running = req.into_inner().running;
        let stop = self.write(|st| st.heartbeat(&m, &running, now_ms()))?;
        Ok(Response::new(pb::HeartbeatResponse { stop }))
    }

    async fn submit(
        &self,
        req: Request<pb::SubmitRequest>,
    ) -> Result<Response<pb::SubmitResponse>, Status> {
        let m = self.member(&req)?;
        let spec = req
            .into_inner()
            .spec
            .ok_or_else(|| Status::invalid_argument("spec is required"))?;
        let job_id = self.write(|st| st.submit(&m, spec, now_ms()))?;
        Ok(Response::new(pb::SubmitResponse { job_id }))
    }

    async fn get_job(&self, req: Request<pb::GetJobRequest>) -> Result<Response<pb::Job>, Status> {
        self.member(&req)?;
        let id = req.into_inner().job_id;
        let t = self.timeouts;
        let job = self.read(|st| Ok(st.to_pb(st.job(&id)?, t, now_ms())))?;
        Ok(Response::new(job))
    }

    async fn list_jobs(
        &self,
        req: Request<pb::ListJobsRequest>,
    ) -> Result<Response<pb::ListJobsResponse>, Status> {
        self.member(&req)?;
        let f = req.into_inner();
        let t = self.timeouts;
        let jobs = self.read(|st| {
            let now = now_ms();
            Ok(st
                .jobs()
                .map(|j| st.to_pb(j, t, now))
                .filter(|j| f.user.is_empty() || j.spec.as_ref().is_some_and(|s| s.user == f.user))
                .filter(|j| f.member.is_empty() || j.member == f.member)
                .filter(|j| !f.active_only || !terminal(j.state))
                .collect::<Vec<_>>())
        })?;
        let mut jobs = jobs;
        jobs.sort_by_key(|j| j.submit_time_unix_ms);
        Ok(Response::new(pb::ListJobsResponse { jobs }))
    }

    async fn cancel(
        &self,
        req: Request<pb::CancelRequest>,
    ) -> Result<Response<pb::CancelResponse>, Status> {
        self.member(&req)?;
        let r = req.into_inner();
        self.write(|st| st.cancel(&r.job_id, &r.reason, now_ms()))?;
        Ok(Response::new(pb::CancelResponse {}))
    }

    async fn list_offers(
        &self,
        req: Request<pb::ListOffersRequest>,
    ) -> Result<Response<pb::ListOffersResponse>, Status> {
        let m = self.member(&req)?;
        let limit = req.into_inner().limit.max(0) as usize;
        let t = self.timeouts;
        let jobs = self.read(|st| {
            let now = now_ms();
            Ok(st
                .offers(&m, limit)?
                .into_iter()
                .map(|j| st.to_pb(j, t, now))
                .collect())
        })?;
        Ok(Response::new(pb::ListOffersResponse { jobs }))
    }

    async fn claim(
        &self,
        req: Request<pb::ClaimRequest>,
    ) -> Result<Response<pb::ClaimResponse>, Status> {
        let m = self.member(&req)?;
        let id = req.into_inner().job_id;
        let t = self.timeouts;
        let job = self.write(|st| {
            let now = now_ms();
            let attempt = st.claim(&m, &id, now)?.attempt;
            let j = st.to_pb(st.job(&id)?, t, now);
            Ok((attempt, j))
        })?;
        Ok(Response::new(pb::ClaimResponse {
            attempt: job.0,
            job: Some(job.1),
        }))
    }

    async fn start(
        &self,
        req: Request<pb::StartRequest>,
    ) -> Result<Response<pb::StartResponse>, Status> {
        let m = self.member(&req)?;
        let r = req.into_inner();
        self.write(|st| st.start(&m, &r, now_ms()))?;
        Ok(Response::new(pb::StartResponse {}))
    }

    async fn finish(
        &self,
        req: Request<pb::FinishRequest>,
    ) -> Result<Response<pb::FinishResponse>, Status> {
        let m = self.member(&req)?;
        let r = req.into_inner();
        self.write(|st| st.finish(&m, &r, now_ms()))?;
        Ok(Response::new(pb::FinishResponse {}))
    }

    async fn release(
        &self,
        req: Request<pb::ReleaseRequest>,
    ) -> Result<Response<pb::ReleaseResponse>, Status> {
        let m = self.member(&req)?;
        let r = req.into_inner();
        self.write(|st| st.release(&m, &r, now_ms()))?;
        Ok(Response::new(pb::ReleaseResponse {}))
    }
}

fn terminal(state: i32) -> bool {
    [
        pb::JobState::Done,
        pb::JobState::Failed,
        pb::JobState::Cancelled,
    ]
    .iter()
    .any(|s| *s as i32 == state)
}

/// Serves the hub until the process ends. Returns early only on a setup error.
pub async fn serve(cfg: FederationHubConfig, state_dir: PathBuf) -> anyhow::Result<()> {
    let hub = Arc::new(Hub::open(&cfg, &state_dir)?);
    let listen = if cfg.listen.is_empty() {
        "0.0.0.0:7443"
    } else {
        cfg.listen.as_str()
    };
    let addr: SocketAddr = listen.parse()?;
    let sweeper = hub.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            sweeper.sweep();
        }
    });
    info!(%addr, members = hub.tokens.len(), "federation hub: Edge API listening");
    tonic::transport::Server::builder()
        .add_service(EdgeServer::from_arc(hub))
        .serve(addr)
        .await?;
    Ok(())
}

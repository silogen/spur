// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Experimental federation member loop for the Edge API hub.
//!
//! When `[federation] hub` is set, the Raft leader dials the Edge API hub (outbound only) and:
//! - registers this cluster as a member (labels, total capacity);
//! - claims queued federation jobs that fit the free GPUs now, and submits each
//!   one into this controller as the job's user (the module is trusted: no RPC identity path);
//! - reports Start when the local job runs and Finish when it ends;
//! - sends a heartbeat with its running jobs and cancels the runs the hub says to stop.
//!
//! The local job name is `fed:<job>:<attempt>`. A new leader rebuilds its run table from
//! these names, so a controller restart neither loses nor duplicates a run.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use spur_core::config::FederationConfig;
use spur_core::gpu_request::GpuRequest;
use spur_core::job::{JobId, JobSpec, JobState};
use spur_proto::edge_v0::edge_client::EdgeClient;
use spur_proto::edge_v0::{
    ClaimRequest, FinishRequest, HeartbeatRequest, ListOffersRequest, RegisterRequest,
    ReleaseRequest, Resources, RunRef, StartRequest,
};
use tonic::transport::Channel;
use tonic::{Code, Request};
use tracing::{debug, info, warn};

use crate::cluster::{ClusterManager, JobFilter};
use crate::raft::RaftHandle;

const NAME_PREFIX: &str = "fed:";
const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
const REGISTER_EVERY: Duration = Duration::from_secs(60);
const DEFAULT_WORK_DIR: &str = "/var/tmp/spur-fed";
const DEFAULT_MAX_JOBS: usize = 8;
const GPU_MODEL_LABEL: &str = "gpu-model";
const RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
struct Run {
    local: JobId,
    attempt: i32,
    started: bool,
    gpus: u32,
    gpu_type: Option<String>,
}

#[derive(Default)]
struct Member {
    client: Option<EdgeClient<Channel>>,
    token: String,
    runs: HashMap<String, Run>,
    recovered: bool,
    last_heartbeat: Option<Instant>,
    last_register: Option<Instant>,
}

pub async fn run(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>) {
    let mut m = Member::default();
    loop {
        let fed = cluster.config().federation.clone();
        let poll = Duration::from_millis(if fed.poll_ms == 0 { 1000 } else { fed.poll_ms });
        let Some(hub) = fed.hub.clone() else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        if !raft.is_leader() {
            // A follower must not act; the new leader rebuilds the run table.
            m = Member::default();
            tokio::time::sleep(poll).await;
            continue;
        }
        if let Err(e) = m.tick(&cluster, &fed, &hub).await {
            warn!(error = %e, "federation member: tick failed; reconnecting");
            m.client = None;
            m.last_register = None;
        }
        tokio::time::sleep(poll).await;
    }
}

fn work_dir(fed: &FederationConfig) -> String {
    if fed.work_dir.is_empty() {
        DEFAULT_WORK_DIR.to_string()
    } else {
        fed.work_dir.clone()
    }
}

impl Member {
    fn req<T>(&self, msg: T) -> Request<T> {
        let mut r = Request::new(msg);
        if let Ok(v) = format!("Bearer {}", self.token).parse() {
            r.metadata_mut().insert("authorization", v);
        }
        r
    }

    async fn tick(
        &mut self,
        cluster: &Arc<ClusterManager>,
        fed: &FederationConfig,
        hub: &str,
    ) -> anyhow::Result<()> {
        if self.client.is_none() {
            let path = fed
                .token_file
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("[federation] token_file is not set"))?;
            self.token = std::fs::read_to_string(path)?.trim().to_string();
            let channel = Channel::from_shared(hub.to_string())?
                .connect_timeout(RPC_TIMEOUT)
                .timeout(RPC_TIMEOUT)
                .connect()
                .await?;
            self.client = Some(EdgeClient::new(channel));
            ensure_work_dir(&work_dir(fed))?;
            info!(hub, "federation member: connected to hub");
        }
        if !self.recovered {
            self.recover(cluster);
            self.recovered = true;
        }
        if self
            .last_register
            .is_none_or(|t| t.elapsed() >= REGISTER_EVERY)
        {
            self.register(cluster, fed).await?;
            self.last_register = Some(Instant::now());
        }
        if self
            .last_heartbeat
            .is_none_or(|t| t.elapsed() >= HEARTBEAT_EVERY)
        {
            self.heartbeat(cluster).await?;
            self.last_heartbeat = Some(Instant::now());
        }
        self.track(cluster).await?;
        let max = if fed.max_jobs == 0 {
            DEFAULT_MAX_JOBS
        } else {
            fed.max_jobs as usize
        };
        if self.runs.len() < max {
            self.claim(cluster, fed, max - self.runs.len()).await?;
        }
        Ok(())
    }

    fn recover(&mut self, cluster: &ClusterManager) {
        let states = [
            JobState::Pending,
            JobState::Running,
            JobState::Completing,
            JobState::Suspended,
        ];
        let filter = JobFilter {
            states: &states,
            user: None,
            partition: None,
            account: None,
            name: None,
            qos: None,
            reservation: None,
            job_ids: &[],
            nodes: &[],
        };
        for job in cluster.get_jobs(&filter) {
            let Some((id, attempt)) = parse_name(&job.spec.name) else {
                continue;
            };
            let gpus = job.spec.gpus.as_ref().map_or(0, |g| g.count);
            let gpu_type = job.spec.gpus.as_ref().and_then(|g| g.gpu_type.clone());
            info!(job = %id, attempt, local = job.job_id, "federation member: recovered run");
            self.runs.insert(
                id,
                Run {
                    local: job.job_id,
                    attempt,
                    started: false,
                    gpus,
                    gpu_type,
                },
            );
        }
    }

    async fn register(
        &mut self,
        cluster: &ClusterManager,
        fed: &FederationConfig,
    ) -> anyhow::Result<()> {
        let (mut cpus, mut mem, mut gpus) = (0u32, 0u64, 0u32);
        let mut types: Vec<String> = Vec::new();
        for node in cluster.get_nodes() {
            cpus += node.total_resources.cpus;
            mem += node.total_resources.memory_mb;
            for (t, n) in node.total_resources.gpu_counts() {
                gpus += n;
                if !types.contains(&t) {
                    types.push(t);
                }
            }
        }
        let mut labels = fed.labels.clone();
        if types.len() == 1 && !labels.contains_key(GPU_MODEL_LABEL) {
            labels.insert(GPU_MODEL_LABEL.to_string(), types[0].clone());
        }
        let req = self.req(RegisterRequest {
            labels,
            capacity: Some(Resources {
                cpus: cpus as i32,
                memory_mb: mem as i64,
                gpus: gpus as i32,
            }),
            version: format!("spurctld-{}", env!("CARGO_PKG_VERSION")),
        });
        let resp = self.client()?.register(req).await?.into_inner();
        info!(member = %resp.member, cpus, gpus, "federation member: registered");
        Ok(())
    }

    async fn heartbeat(&mut self, cluster: &Arc<ClusterManager>) -> anyhow::Result<()> {
        let running = self
            .runs
            .iter()
            .map(|(id, r)| RunRef {
                job_id: id.clone(),
                attempt: r.attempt,
            })
            .collect();
        let req = self.req(HeartbeatRequest { running });
        let resp = self.client()?.heartbeat(req).await?.into_inner();
        for stop in resp.stop {
            let Some(run) = self.runs.get(&stop.job_id) else {
                continue;
            };
            if run.attempt != stop.attempt {
                continue;
            }
            info!(job = %stop.job_id, local = run.local, reason = %stop.reason,
                "federation member: stop from hub; cancelling local job");
            cancel_local(cluster, run.local);
            self.runs.remove(&stop.job_id);
        }
        Ok(())
    }

    async fn track(&mut self, cluster: &Arc<ClusterManager>) -> anyhow::Result<()> {
        let ids: Vec<String> = self.runs.keys().cloned().collect();
        for id in ids {
            let Some(run) = self.runs.get(&id).cloned() else {
                continue;
            };
            let Some(job) = cluster.get_job(run.local) else {
                self.finish(&id, &run, 1, true, "local job not found")
                    .await?;
                continue;
            };
            let native = run.local.to_string();
            match job.state {
                JobState::Running | JobState::Completing if !run.started => {
                    let req = self.req(StartRequest {
                        job_id: id.clone(),
                        attempt: run.attempt,
                        native_id: native,
                    });
                    match self.client()?.start(req).await {
                        Ok(_) => {
                            info!(job = %id, local = run.local, "federation member: started");
                            if let Some(r) = self.runs.get_mut(&id) {
                                r.started = true;
                            }
                        }
                        Err(s) if s.code() == Code::FailedPrecondition => {
                            warn!(job = %id, error = %s, "federation member: lost ownership; cancelling");
                            cancel_local(cluster, run.local);
                            self.runs.remove(&id);
                        }
                        Err(s) => return Err(s.into()),
                    }
                }
                s if s.is_terminal() => {
                    if !run.started {
                        // A short job can end between two passes. Start first, so the
                        // hub has a start time; ignore a refusal, Finish decides.
                        let req = self.req(StartRequest {
                            job_id: id.clone(),
                            attempt: run.attempt,
                            native_id: native,
                        });
                        let _ = self.client()?.start(req).await;
                    }
                    let ec = job.exit_code.unwrap_or(0);
                    let failed = s != JobState::Completed && ec == 0;
                    let msg = if failed {
                        format!("local state {s:?}")
                    } else {
                        String::new()
                    };
                    self.finish(&id, &run, ec, failed, &msg).await?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn finish(
        &mut self,
        id: &str,
        run: &Run,
        exit_code: i32,
        failed: bool,
        message: &str,
    ) -> anyhow::Result<()> {
        let req = self.req(FinishRequest {
            job_id: id.to_string(),
            attempt: run.attempt,
            exit_code,
            message: message.to_string(),
            failed,
        });
        match self.client()?.finish(req).await {
            Ok(_) => {
                info!(job = %id, local = run.local, exit_code, failed, "federation member: finished")
            }
            Err(s) if s.code() == Code::FailedPrecondition => {
                warn!(job = %id, error = %s, "federation member: finish refused (not the owner)")
            }
            Err(s) => return Err(s.into()),
        }
        self.runs.remove(id);
        Ok(())
    }

    async fn claim(
        &mut self,
        cluster: &Arc<ClusterManager>,
        fed: &FederationConfig,
        mut slots: usize,
    ) -> anyhow::Result<()> {
        let req = self.req(ListOffersRequest {
            limit: (slots * 4) as i32,
        });
        let offers = self.client()?.list_offers(req).await?.into_inner().jobs;
        if offers.is_empty() {
            return Ok(());
        }
        let mut free = self.free_gpus(cluster);
        let dir = work_dir(fed);
        for job in offers {
            if slots == 0 {
                break;
            }
            if self.runs.contains_key(&job.id) {
                continue;
            }
            let Some(spec) = job.spec.clone() else {
                continue;
            };
            // Preflight: the user exists here and the GPUs are free now, so the job
            // does not wait in the local queue while the hub thinks it is claimed.
            let Ok((uid, gid)) = spur_core::auth::resolve_unix_credentials(&spec.user) else {
                debug!(job = %job.id, user = %spec.user, "federation member: unknown user; skip");
                continue;
            };
            let need = spec.resources.as_ref().map_or(0, |r| r.gpus.max(0) as u32);
            let gpu_type = (!spec.gpu_type.is_empty()).then(|| spec.gpu_type.clone());
            if need > 0 && !take(&mut free, gpu_type.as_deref(), need) {
                continue;
            }
            let claim = self.req(ClaimRequest {
                job_id: job.id.clone(),
            });
            let attempt = match self.client()?.claim(claim).await {
                Ok(r) => r.into_inner().attempt,
                Err(s) if s.code() == Code::Aborted => continue,
                Err(s) => {
                    warn!(job = %job.id, error = %s, "federation member: claim failed");
                    continue;
                }
            };
            let local_spec = build_spec(
                &job.id,
                attempt,
                &spec,
                uid,
                gid,
                need,
                gpu_type.clone(),
                &dir,
            );
            match cluster.submit_job(local_spec) {
                Ok(out) => {
                    info!(job = %job.id, attempt, user = %spec.user, local = out.job_id,
                        "federation member: claimed and submitted");
                    self.runs.insert(
                        job.id.clone(),
                        Run {
                            local: out.job_id,
                            attempt,
                            started: false,
                            gpus: need,
                            gpu_type,
                        },
                    );
                    slots -= 1;
                }
                Err(e) => {
                    warn!(job = %job.id, error = %e, "federation member: local submit failed; releasing");
                    let rel = self.req(ReleaseRequest {
                        job_id: job.id.clone(),
                        attempt,
                        reason: e.to_string(),
                    });
                    let _ = self.client()?.release(rel).await;
                }
            }
        }
        Ok(())
    }

    fn free_gpus(&self, cluster: &ClusterManager) -> HashMap<String, u32> {
        let mut free: HashMap<String, u32> = HashMap::new();
        for node in cluster.get_nodes() {
            if !node.state.is_available() {
                continue;
            }
            for t in node.total_resources.gpu_counts().into_keys() {
                let n = node
                    .total_resources
                    .available_device_ids(&node.alloc_resources, "gpu", Some(&t))
                    .len() as u32;
                *free.entry(t).or_default() += n;
            }
        }
        for run in self.runs.values().filter(|r| !r.started && r.gpus > 0) {
            take(&mut free, run.gpu_type.as_deref(), run.gpus);
        }
        free
    }

    fn client(&mut self) -> anyhow::Result<&mut EdgeClient<Channel>> {
        self.client
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("not connected"))
    }
}

fn take(free: &mut HashMap<String, u32>, typ: Option<&str>, mut n: u32) -> bool {
    if let Some(t) = typ {
        let have = free.entry(t.to_string()).or_default();
        if *have < n {
            return false;
        }
        *have -= n;
        return true;
    }
    if free.values().sum::<u32>() < n {
        return false;
    }
    for v in free.values_mut() {
        let d = (*v).min(n);
        *v -= d;
        n -= d;
    }
    true
}

fn parse_name(name: &str) -> Option<(String, i32)> {
    let rest = name.strip_prefix(NAME_PREFIX)?;
    let (id, attempt) = rest.rsplit_once(':')?;
    Some((id.to_string(), attempt.parse().ok()?))
}

#[allow(clippy::too_many_arguments)]
fn build_spec(
    id: &str,
    attempt: i32,
    spec: &spur_proto::edge_v0::JobSpec,
    uid: u32,
    gid: u32,
    gpus: u32,
    gpu_type: Option<String>,
    dir: &str,
) -> JobSpec {
    let mut s = JobSpec {
        name: format!("{NAME_PREFIX}{id}:{attempt}"),
        user: spec.user.clone(),
        uid,
        gid,
        work_dir: dir.to_string(),
        script: Some(spec.script.clone()),
        stdout_path: Some(format!("{dir}/{id}.out")),
        stderr_path: Some(format!("{dir}/{id}.out")),
        comment: Some(format!("federation job {id} attempt {attempt}")),
        ..JobSpec::default()
    };
    let home = nix::unistd::User::from_name(&spec.user)
        .ok()
        .flatten()
        .map_or_else(
            || "/tmp".to_string(),
            |u| u.dir.to_string_lossy().into_owned(),
        );
    for (k, v) in [
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ),
        ("HOME", home.as_str()),
        ("USER", spec.user.as_str()),
        ("LOGNAME", spec.user.as_str()),
        ("SPUR_FEDERATION_JOB_ID", id),
    ] {
        s.environment.insert(k.to_string(), v.to_string());
    }
    if gpus > 0 {
        s.gpus = Some(GpuRequest::new(gpus, gpu_type));
    }
    if let Some(r) = &spec.resources {
        if r.cpus > 1 {
            s.cpus_per_task = r.cpus as u32;
        }
    }
    if !spec.account.is_empty() {
        s.account = Some(spec.account.clone());
    }
    if !spec.qos.is_empty() {
        s.qos = Some(spec.qos.clone());
    }
    if spec.time_limit_minutes > 0 {
        s.time_limit = Some(chrono::Duration::minutes(spec.time_limit_minutes as i64));
    }
    s
}

fn cancel_local(cluster: &Arc<ClusterManager>, local: JobId) {
    if let Err(e) = cluster.cancel_job_as_system(local) {
        debug!(local, error = ?e, "federation member: local cancel (may be terminal)");
        return;
    }
    if let Some(job) = cluster.get_job(local) {
        let c = cluster.clone();
        tokio::spawn(async move {
            crate::scheduler_loop::send_cancel_to_nodes(
                &c,
                job.job_id,
                job.run_attempt,
                &job.allocated_nodes,
                0,
            )
            .await;
        });
    }
}

fn ensure_work_dir(dir: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o1777))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_round_trip() {
        assert_eq!(
            parse_name("fed:fed-abc12:3"),
            Some(("fed-abc12".to_string(), 3))
        );
        assert_eq!(parse_name("fed:x"), None);
        assert_eq!(parse_name("myjob"), None);
    }

    #[test]
    fn take_typed_and_untyped() {
        let mut f: HashMap<String, u32> =
            [("mi300x".to_string(), 3), ("mi355x".to_string(), 2)].into();
        assert!(take(&mut f, Some("mi300x"), 2));
        assert!(!take(&mut f, Some("mi300x"), 2));
        assert!(!take(&mut f, Some("mi999"), 1));
        assert!(take(&mut f, None, 3));
        assert!(!take(&mut f, None, 1));
    }

    #[test]
    fn spec_maps_resources_and_identity() {
        let edge = spur_proto::edge_v0::JobSpec {
            user: "alice".into(),
            script: "#!/bin/bash\ntrue\n".into(),
            account: "team-a".into(),
            qos: "high".into(),
            time_limit_minutes: 30,
            resources: Some(Resources {
                cpus: 4,
                memory_mb: 0,
                gpus: 2,
            }),
            ..Default::default()
        };
        let s = build_spec(
            "fed-1",
            2,
            &edge,
            2001,
            2001,
            2,
            Some("mi300x".into()),
            "/w",
        );
        assert_eq!(s.name, "fed:fed-1:2");
        assert_eq!((s.user.as_str(), s.uid, s.gid), ("alice", 2001, 2001));
        assert_eq!(s.gpus, Some(GpuRequest::new(2, Some("mi300x".into()))));
        assert_eq!(s.cpus_per_task, 4);
        assert_eq!(s.account.as_deref(), Some("team-a"));
        assert_eq!(s.qos.as_deref(), Some("high"));
        assert_eq!(s.stdout_path.as_deref(), Some("/w/fed-1.out"));
        assert_eq!(
            s.environment
                .get("SPUR_FEDERATION_JOB_ID")
                .map(String::as_str),
            Some("fed-1")
        );
    }
}

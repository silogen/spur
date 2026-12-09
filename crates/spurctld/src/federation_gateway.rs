// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Experimental federation gateway for the Spur CLI.
//!
//! When `[federation] hub` is set, this controller also sends user requests to the Edge API hub:
//! - `sbatch -M <cluster>` or `--cluster-constraint k=v` submits the job to the hub;
//! - `squeue --federation` adds the hub jobs, with the member that runs each one;
//! - `scancel <federated id>` cancels the hub job.
//!
//! A federated job ID is a Slurm-style 32-bit ID: `(origin << 26) | (hash(hub id) & 0x3ffffff)`.
//! `origin` (1..=63) comes from the submitting member name, so a local job ID (< 2^26) and a
//! federated ID never overlap, and no controller keeps an ID table.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use spur_core::config::FederationConfig;
use spur_proto::edge_v0::edge_client::EdgeClient;
use spur_proto::edge_v0::{
    CancelRequest, Job as HubJob, JobSpec as HubSpec, JobState as HubState, ListJobsRequest,
    Resources, SubmitRequest,
};
use spur_proto::proto::{JobInfo, JobState};
use tonic::transport::Channel;
use tonic::{Request, Status};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const ORIGIN_SHIFT: u32 = 26;
const LOCAL_MASK: u32 = (1 << ORIGIN_SHIFT) - 1;
const DEFAULT_PRIORITY: i32 = 50;
pub const PARTITION: &str = "federation";
pub const NATIVE_PREFIX: &str = "fed:";

fn fnv1a(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

fn origin_id(member: &str) -> u32 {
    if member.is_empty() {
        63
    } else {
        fnv1a(member) % 62 + 1
    }
}

/// The federated job ID of a hub job.
pub fn fed_id(job: &HubJob) -> u32 {
    let origin = job
        .spec
        .as_ref()
        .map(|s| s.origin_member.as_str())
        .unwrap_or_default();
    (origin_id(origin) << ORIGIN_SHIFT) | (fnv1a(&job.id) & LOCAL_MASK)
}

/// True when `id` can only be a federated job ID.
pub fn is_fed_id(id: u32) -> bool {
    id >> ORIGIN_SHIFT != 0
}

/// True when the request must go to the hub: it names a cluster other than this one, or
/// it selects members by label.
pub fn wants_hub(clusters: &[String], constraints: &[String], local: &str) -> bool {
    !constraints.is_empty() || clusters.iter().any(|c| c != local)
}

pub struct Gateway {
    client: EdgeClient<Channel>,
    token: String,
}

impl Gateway {
    pub async fn connect(fed: &FederationConfig) -> Result<Self, Status> {
        let hub = fed
            .hub
            .as_deref()
            .ok_or_else(|| Status::failed_precondition("federation hub is not configured"))?;
        let path = fed
            .token_file
            .as_deref()
            .ok_or_else(|| Status::failed_precondition("[federation] token_file is not set"))?;
        let token = std::fs::read_to_string(path)
            .map_err(|e| Status::failed_precondition(format!("read {path}: {e}")))?
            .trim()
            .to_string();
        let channel = Channel::from_shared(hub.to_string())
            .map_err(|e| Status::failed_precondition(format!("bad hub address {hub}: {e}")))?
            .connect_timeout(RPC_TIMEOUT)
            .timeout(RPC_TIMEOUT)
            .connect()
            .await
            .map_err(|e| Status::unavailable(format!("federation hub {hub}: {e}")))?;
        Ok(Self {
            client: EdgeClient::new(channel),
            token,
        })
    }

    fn req<T>(&self, msg: T) -> Result<Request<T>, Status> {
        let mut r = Request::new(msg);
        let v = format!("Bearer {}", self.token)
            .parse()
            .map_err(|_| Status::internal("federation token is not valid metadata"))?;
        r.metadata_mut().insert("authorization", v);
        Ok(r)
    }

    /// Submit to the hub and return the federated job ID.
    pub async fn submit(&mut self, spec: HubSpec) -> Result<u32, Status> {
        let origin = spec.origin_member.clone();
        let r = self.req(SubmitRequest { spec: Some(spec) })?;
        let id = self.client.submit(r).await?.into_inner().job_id;
        let probe = HubJob {
            id,
            spec: Some(HubSpec {
                origin_member: origin,
                ..Default::default()
            }),
            ..Default::default()
        };
        Ok(fed_id(&probe))
    }

    pub async fn list(&mut self, user: Option<&str>) -> Result<Vec<HubJob>, Status> {
        let r = self.req(ListJobsRequest {
            user: user.unwrap_or_default().to_string(),
            ..Default::default()
        })?;
        Ok(self.client.list_jobs(r).await?.into_inner().jobs)
    }

    pub async fn find(&mut self, id: u32) -> Result<Option<HubJob>, Status> {
        Ok(self.list(None).await?.into_iter().find(|j| fed_id(j) == id))
    }

    pub async fn cancel(&mut self, hub_id: &str, by: &str) -> Result<(), Status> {
        let r = self.req(CancelRequest {
            job_id: hub_id.to_string(),
            reason: format!("scancel by {by}"),
        })?;
        self.client.cancel(r).await?;
        Ok(())
    }
}

/// Build the hub spec from a bound local spec. Only batch scripts can run on another member.
pub fn hub_spec(
    core: &spur_core::job::JobSpec,
    clusters: Vec<String>,
    constraints: Vec<String>,
    origin: &str,
) -> Result<HubSpec, Status> {
    if clusters.len() > 1 {
        return Err(Status::invalid_argument(
            "a federation job can name at most one cluster",
        ));
    }
    let script = core
        .script
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Status::invalid_argument("a federation job needs a batch script"))?;
    let demand = spur_core::gpu_request::resolve_gpu_demand(core)
        .map_err(|e| Status::invalid_argument(e.to_string()))?;
    let gpus = i32::try_from(demand.total()).unwrap_or(i32::MAX);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    Ok(HubSpec {
        name: core.name.clone(),
        user: core.user.clone(),
        account: core.account.clone().unwrap_or_default(),
        qos: core.qos.clone().unwrap_or_default(),
        script,
        resources: Some(Resources {
            cpus: i32::try_from(core.cpus_per_task.max(1) * core.num_tasks.max(1))
                .unwrap_or(i32::MAX),
            memory_mb: 0,
            gpus,
        }),
        gpu_type: demand.gpu_type().unwrap_or_default().to_string(),
        nodes: i32::try_from(core.num_nodes.max(1)).unwrap_or(1),
        time_limit_minutes: core
            .time_limit
            .map(|d| i32::try_from(d.num_minutes()).unwrap_or(i32::MAX))
            .unwrap_or_default(),
        clusters,
        constraints,
        priority: core
            .priority
            .and_then(|p| i32::try_from(p).ok())
            .unwrap_or(DEFAULT_PRIORITY),
        quota_group: String::new(),
        origin_member: origin.to_string(),
        origin_native_id: String::new(),
        request_id: format!("{origin}-{nanos:x}"),
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn ts(ms: i64) -> Option<prost_types::Timestamp> {
    (ms > 0).then(|| prost_types::Timestamp {
        seconds: ms / 1000,
        nanos: i32::try_from((ms % 1000) * 1_000_000).unwrap_or(0),
    })
}

fn state(j: &HubJob) -> JobState {
    match HubState::try_from(j.state).unwrap_or(HubState::Unspecified) {
        HubState::Running => JobState::JobRunning,
        HubState::Done => JobState::JobCompleted,
        HubState::Failed | HubState::Unschedulable => JobState::JobFailed,
        HubState::Cancelled => JobState::JobCancelled,
        _ => JobState::JobPending,
    }
}

/// A hub job as a `squeue` row: CLUSTER = member, NODELIST = native ID on that member.
pub fn to_job_info(j: &HubJob) -> JobInfo {
    let spec = j.spec.clone().unwrap_or_default();
    let gpus = spec.resources.map(|r| r.gpus).unwrap_or_default();
    let detail = match (gpus, spec.gpu_type.as_str()) {
        (0, _) => String::new(),
        (n, "") => format!("gpu:{n}"),
        (n, t) => format!("gpu:{t}:{n}"),
    };
    let st = state(j);
    let reason = if st == JobState::JobPending {
        if j.reason.is_empty() {
            format!(
                "{:?}",
                HubState::try_from(j.state).unwrap_or(HubState::Unspecified)
            )
        } else {
            j.reason.clone()
        }
    } else {
        j.message.clone()
    };
    let end_ms = if j.finish_time_unix_ms > 0 {
        j.finish_time_unix_ms
    } else {
        now_ms()
    };
    let run_time = (j.start_time_unix_ms > 0).then(|| prost_types::Duration {
        seconds: (end_ms - j.start_time_unix_ms).max(0) / 1000,
        nanos: 0,
    });
    JobInfo {
        job_id: fed_id(j),
        run_time,
        name: spec.name,
        user: spec.user,
        account: spec.account,
        partition: PARTITION.to_string(),
        state: st as i32,
        state_reason: reason,
        submit_time: ts(j.submit_time_unix_ms),
        start_time: ts(j.start_time_unix_ms),
        num_nodes: u32::try_from(spec.nodes.max(1)).unwrap_or(1),
        nodelist: j.native_id.clone(),
        req_gpus: u32::try_from(gpus).unwrap_or_default(),
        req_gpus_detail: detail,
        cluster: j.member.clone(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, origin: &str) -> HubJob {
        HubJob {
            id: id.into(),
            spec: Some(HubSpec {
                origin_member: origin.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn fed_ids_never_look_local() {
        for (id, origin) in [("fed-abcde", "spur-a"), ("fed-x", ""), ("r-1", "spur-c")] {
            let f = fed_id(&job(id, origin));
            assert!(is_fed_id(f), "{f}");
            assert_eq!(f, fed_id(&job(id, origin)));
        }
        assert!(!is_fed_id(LOCAL_MASK));
    }

    #[test]
    fn origin_is_in_the_high_bits() {
        let a = fed_id(&job("fed-1", "spur-a"));
        let b = fed_id(&job("fed-1", "spur-b"));
        assert_eq!(a & LOCAL_MASK, b & LOCAL_MASK);
        assert_eq!(a >> ORIGIN_SHIFT, origin_id("spur-a"));
    }

    #[test]
    fn only_remote_or_labelled_requests_go_to_the_hub() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(!wants_hub(&[], &[], "spur-a"));
        assert!(!wants_hub(&s(&["spur-a"]), &[], "spur-a"));
        assert!(wants_hub(&s(&["spur-b"]), &[], "spur-a"));
        assert!(wants_hub(&[], &s(&["gpu-model=mi300x"]), "spur-a"));
    }

    #[test]
    fn hub_job_maps_to_a_squeue_row() {
        let mut j = job("fed-q", "spur-a");
        j.state = HubState::Running as i32;
        j.member = "spur-b".into();
        j.native_id = "42".into();
        if let Some(s) = j.spec.as_mut() {
            s.resources = Some(Resources {
                gpus: 2,
                ..Default::default()
            });
            s.gpu_type = "mi355x".into();
        }
        let info = to_job_info(&j);
        assert_eq!(info.cluster, "spur-b");
        assert_eq!(info.nodelist, "42");
        assert_eq!(info.state, JobState::JobRunning as i32);
        assert_eq!(info.req_gpus_detail, "gpu:mi355x:2");
        assert_eq!(info.partition, PARTITION);
    }
}

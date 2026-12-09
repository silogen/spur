// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Federation queue state. Pure and synchronous: every call takes `now_ms`, so the
//! state machine is testable without a clock or a network.

use std::collections::{BTreeMap, HashMap};

use prost::Message;
use serde::{Deserialize, Serialize};
use spur_proto::edge_v0 as pb;

pub const LABEL_MEMBER: &str = "member";
pub const LABEL_GPU_MODEL: &str = "gpu-model";

#[derive(Debug, PartialEq, Eq)]
pub enum HubError {
    NotFound(String),
    /// Another member owns the job. The caller tries the next offer.
    Lost(String),
    /// The caller is not the owner of this attempt. It must stop the run.
    Stale(String),
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Queued,
    Claimed,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl Phase {
    fn terminal(self) -> bool {
        matches!(self, Phase::Done | Phase::Failed | Phase::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedJob {
    pub id: String,
    seq: u64,
    /// prost-encoded `pb::JobSpec`: the wire type has no serde.
    spec: Vec<u8>,
    request_key: Option<String>,
    pub phase: Phase,
    pub member: Option<String>,
    /// Bumped on every claim; fences a member that lost the job.
    pub attempt: i32,
    native_id: String,
    exit_code: Option<i32>,
    message: String,
    cancel_requested: bool,
    submit_ms: i64,
    phase_since_ms: i64,
    start_ms: i64,
    finish_ms: i64,
}

impl FedJob {
    pub fn spec(&self) -> pb::JobSpec {
        pb::JobSpec::decode(self.spec.as_slice()).unwrap_or_default()
    }

    fn set_phase(&mut self, phase: Phase, now_ms: i64) {
        self.phase = phase;
        self.phase_since_ms = now_ms;
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Member {
    labels: BTreeMap<String, String>,
    cpus: i32,
    memory_mb: i64,
    gpus: i32,
    version: String,
    last_seen_ms: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub claimed_ms: i64,
    pub running_stale_ms: i64,
    pub member_stale_ms: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HubState {
    next_seq: u64,
    jobs: BTreeMap<String, FedJob>,
    members: BTreeMap<String, Member>,
    requests: HashMap<String, String>,
}

impl HubState {
    pub fn register(&mut self, member: &str, req: &pb::RegisterRequest, now_ms: i64) {
        let mut labels: BTreeMap<String, String> = req.labels.clone().into_iter().collect();
        labels.insert(LABEL_MEMBER.to_string(), member.to_string());
        let cap = req.capacity.unwrap_or_default();
        self.members.insert(
            member.to_string(),
            Member {
                labels,
                cpus: cap.cpus,
                memory_mb: cap.memory_mb,
                gpus: cap.gpus,
                version: req.version.clone(),
                last_seen_ms: now_ms,
            },
        );
    }

    pub fn heartbeat(
        &mut self,
        member: &str,
        running: &[pb::RunRef],
        now_ms: i64,
    ) -> Result<Vec<pb::StopNotice>, HubError> {
        let m = self
            .members
            .get_mut(member)
            .ok_or_else(|| HubError::NotFound(format!("member {member} is not registered")))?;
        m.last_seen_ms = now_ms;
        let stop = running
            .iter()
            .filter_map(|r| {
                let reason = match self.jobs.get(&r.job_id) {
                    None => "job deleted".to_string(),
                    Some(j) => stop_reason(j, member, r.attempt)?,
                };
                Some(pb::StopNotice {
                    job_id: r.job_id.clone(),
                    attempt: r.attempt,
                    reason,
                })
            })
            .collect();
        Ok(stop)
    }

    pub fn submit(
        &mut self,
        member: &str,
        mut spec: pb::JobSpec,
        now_ms: i64,
    ) -> Result<String, HubError> {
        if spec.script.trim().is_empty() {
            return Err(HubError::Invalid("script is required".into()));
        }
        if spec.clusters.len() > 1 {
            return Err(HubError::Invalid(
                "v0 supports at most one target cluster".into(),
            ));
        }
        if let Some(bad) = spec.constraints.iter().find(|c| !c.contains('=')) {
            return Err(HubError::Invalid(format!(
                "constraint {bad:?} is not key=value"
            )));
        }
        let request_key =
            (!spec.request_id.is_empty()).then(|| format!("{member}/{}", spec.request_id));
        if let Some(id) = request_key.as_ref().and_then(|k| self.requests.get(k)) {
            return Ok(id.clone());
        }
        if spec.origin_member.is_empty() {
            spec.origin_member = member.to_string();
        }
        self.next_seq += 1;
        let id = format!("fed-{}", self.next_seq);
        if let Some(k) = &request_key {
            self.requests.insert(k.clone(), id.clone());
        }
        self.jobs.insert(
            id.clone(),
            FedJob {
                id: id.clone(),
                seq: self.next_seq,
                spec: spec.encode_to_vec(),
                request_key,
                phase: Phase::Queued,
                member: None,
                attempt: 0,
                native_id: String::new(),
                exit_code: None,
                message: String::new(),
                cancel_requested: false,
                submit_ms: now_ms,
                phase_since_ms: now_ms,
                start_ms: 0,
                finish_ms: 0,
            },
        );
        Ok(id)
    }

    pub fn job(&self, id: &str) -> Result<&FedJob, HubError> {
        self.jobs
            .get(id)
            .ok_or_else(|| HubError::NotFound(format!("job {id}")))
    }

    fn job_mut(&mut self, id: &str) -> Result<&mut FedJob, HubError> {
        self.jobs
            .get_mut(id)
            .ok_or_else(|| HubError::NotFound(format!("job {id}")))
    }

    pub fn jobs(&self) -> impl Iterator<Item = &FedJob> {
        self.jobs.values()
    }

    pub fn cancel(&mut self, id: &str, reason: &str, now_ms: i64) -> Result<(), HubError> {
        let j = self.job_mut(id)?;
        if j.phase.terminal() {
            return Ok(());
        }
        j.cancel_requested = true;
        j.message = if reason.is_empty() {
            "cancelled through the federation".into()
        } else {
            reason.to_string()
        };
        j.finish_ms = now_ms;
        j.set_phase(Phase::Cancelled, now_ms);
        Ok(())
    }

    /// Queued jobs this member can run, in queue order.
    pub fn offers(&self, member: &str, limit: usize) -> Result<Vec<&FedJob>, HubError> {
        let m = self
            .members
            .get(member)
            .ok_or_else(|| HubError::NotFound(format!("member {member} is not registered")))?;
        let mut out: Vec<&FedJob> = self
            .jobs
            .values()
            .filter(|j| j.phase == Phase::Queued)
            .filter(|j| {
                let spec = j.spec();
                matches(&spec, &m.labels) && fits(&spec, m)
            })
            .collect();
        out.sort_by_key(|j| (std::cmp::Reverse(j.spec().priority), j.seq));
        if limit > 0 {
            out.truncate(limit);
        }
        Ok(out)
    }

    pub fn claim(&mut self, member: &str, id: &str, now_ms: i64) -> Result<&FedJob, HubError> {
        let labels = self
            .members
            .get(member)
            .map(|m| m.labels.clone())
            .ok_or_else(|| HubError::NotFound(format!("member {member} is not registered")))?;
        let j = self.job_mut(id)?;
        let owned = j.member.as_deref() == Some(member);
        if owned && matches!(j.phase, Phase::Claimed | Phase::Running) {
            return Ok(j);
        }
        if j.phase != Phase::Queued {
            return Err(HubError::Lost(format!("job {id} is {:?}", j.phase)));
        }
        if !matches(&j.spec(), &labels) {
            return Err(HubError::Invalid(format!(
                "job {id} does not select member {member}"
            )));
        }
        j.attempt += 1;
        j.member = Some(member.to_string());
        j.set_phase(Phase::Claimed, now_ms);
        Ok(j)
    }

    fn owned(&mut self, member: &str, id: &str, attempt: i32) -> Result<&mut FedJob, HubError> {
        let j = self.job_mut(id)?;
        if j.member.as_deref() != Some(member) || j.attempt != attempt {
            return Err(HubError::Stale(format!(
                "owner {:?} attempt {}",
                j.member, j.attempt
            )));
        }
        Ok(j)
    }

    pub fn start(
        &mut self,
        member: &str,
        req: &pb::StartRequest,
        now_ms: i64,
    ) -> Result<(), HubError> {
        let j = self.owned(member, &req.job_id, req.attempt)?;
        match j.phase {
            Phase::Running => Ok(()),
            Phase::Claimed => {
                j.set_phase(Phase::Running, now_ms);
                j.start_ms = now_ms;
                if !req.native_id.is_empty() {
                    j.native_id = format!("{member}/{}", req.native_id);
                }
                Ok(())
            }
            p => Err(HubError::Stale(format!("phase {p:?}"))),
        }
    }

    pub fn finish(
        &mut self,
        member: &str,
        req: &pb::FinishRequest,
        now_ms: i64,
    ) -> Result<(), HubError> {
        let j = self.owned(member, &req.job_id, req.attempt)?;
        match j.phase {
            Phase::Done | Phase::Failed => return Ok(()),
            Phase::Claimed | Phase::Running => {}
            p => return Err(HubError::Stale(format!("phase {p:?}"))),
        }
        let failed = req.failed || req.exit_code != 0;
        if !req.failed {
            j.exit_code = Some(req.exit_code);
        }
        j.message = match (req.failed, req.exit_code, req.message.is_empty()) {
            (_, _, false) => req.message.clone(),
            (true, _, true) => "member reported failure".into(),
            (false, 0, true) => String::new(),
            (false, _, true) => "non-zero exit".into(),
        };
        if j.start_ms == 0 {
            j.start_ms = now_ms;
        }
        j.finish_ms = now_ms;
        j.set_phase(if failed { Phase::Failed } else { Phase::Done }, now_ms);
        Ok(())
    }

    pub fn release(
        &mut self,
        member: &str,
        req: &pb::ReleaseRequest,
        now_ms: i64,
    ) -> Result<(), HubError> {
        let j = self.owned(member, &req.job_id, req.attempt)?;
        if j.phase != Phase::Claimed {
            return Err(HubError::Stale(format!("phase {:?}", j.phase)));
        }
        j.member = None;
        j.set_phase(Phase::Queued, now_ms);
        Ok(())
    }

    /// Re-queue claims that did not start, and runs whose member went silent.
    /// Returns the number of jobs changed.
    pub fn sweep(&mut self, t: Timeouts, now_ms: i64) -> usize {
        let silent: Vec<String> = self
            .members
            .iter()
            .filter(|(_, m)| now_ms - m.last_seen_ms > t.running_stale_ms)
            .map(|(n, _)| n.clone())
            .collect();
        let mut changed = 0;
        for j in self.jobs.values_mut() {
            let expired = match j.phase {
                Phase::Claimed => now_ms - j.phase_since_ms > t.claimed_ms,
                Phase::Running => j.member.as_ref().is_some_and(|m| silent.contains(m)),
                _ => false,
            };
            if expired {
                j.member = None;
                j.message = format!("re-queued after attempt {}", j.attempt);
                j.set_phase(Phase::Queued, now_ms);
                changed += 1;
            }
        }
        changed
    }

    pub fn to_pb(&self, j: &FedJob, t: Timeouts, now_ms: i64) -> pb::Job {
        let state = match j.phase {
            Phase::Queued => pb::JobState::Queued,
            Phase::Claimed => pb::JobState::Claimed,
            Phase::Running => pb::JobState::Running,
            Phase::Done => pb::JobState::Done,
            Phase::Failed => pb::JobState::Failed,
            Phase::Cancelled => pb::JobState::Cancelled,
        };
        let spec = j.spec();
        let reason = if j.phase == Phase::Queued {
            self.wait_reason(&spec, t, now_ms)
        } else {
            String::new()
        };
        let member = j.member.clone().unwrap_or_else(|| {
            j.native_id
                .split_once('/')
                .map(|(m, _)| m.to_string())
                .unwrap_or_default()
        });
        pb::Job {
            id: j.id.clone(),
            spec: Some(spec),
            state: state as i32,
            member,
            attempt: j.attempt,
            native_id: j.native_id.clone(),
            exit_code: j.exit_code.unwrap_or(0),
            has_exit_code: j.exit_code.is_some(),
            message: j.message.clone(),
            cancel_requested: j.cancel_requested,
            submit_time_unix_ms: j.submit_ms,
            start_time_unix_ms: j.start_ms,
            finish_time_unix_ms: j.finish_ms,
            reason,
        }
    }

    fn wait_reason(&self, spec: &pb::JobSpec, t: Timeouts, now_ms: i64) -> String {
        let matching: Vec<(&String, &Member)> = self
            .members
            .iter()
            .filter(|(_, m)| matches(spec, &m.labels))
            .collect();
        if matching.is_empty() {
            return format!("no member matches {}", selector_string(spec));
        }
        let large: Vec<_> = matching.iter().filter(|(_, m)| fits(spec, m)).collect();
        if large.is_empty() {
            return format!(
                "no matching member is large enough (matching: {})",
                names(&matching)
            );
        }
        let up: Vec<(&String, &Member)> = large
            .iter()
            .filter(|(_, m)| now_ms - m.last_seen_ms <= t.member_stale_ms)
            .map(|(n, m)| (*n, *m))
            .collect();
        if up.is_empty() {
            let all: Vec<(&String, &Member)> = large.iter().map(|(n, m)| (*n, *m)).collect();
            return format!("matching members are not healthy ({})", names(&all));
        }
        format!("waiting for free capacity on {}", names(&up))
    }
}

fn names(ms: &[(&String, &Member)]) -> String {
    ms.iter()
        .map(|(n, _)| n.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

fn stop_reason(j: &FedJob, member: &str, attempt: i32) -> Option<String> {
    if j.phase == Phase::Cancelled {
        return Some("cancelled".into());
    }
    if j.member.as_deref() != Some(member) {
        return Some("not owner".into());
    }
    if j.attempt != attempt {
        return Some(format!("stale attempt (now {})", j.attempt));
    }
    match j.phase {
        Phase::Claimed | Phase::Running => None,
        p => Some(format!("phase {p:?}")),
    }
}

/// The member labels a job requires: `-M`, the GPU model and `--cluster-constraint`.
fn required_labels(spec: &pb::JobSpec) -> Vec<(String, String)> {
    let mut req = Vec::new();
    if let Some(m) = spec.clusters.first() {
        req.push((LABEL_MEMBER.to_string(), m.clone()));
    }
    if !spec.gpu_type.is_empty() {
        req.push((LABEL_GPU_MODEL.to_string(), spec.gpu_type.clone()));
    }
    for c in &spec.constraints {
        if let Some((k, v)) = c.split_once('=') {
            req.push((k.to_string(), v.to_string()));
        }
    }
    req
}

fn matches(spec: &pb::JobSpec, labels: &BTreeMap<String, String>) -> bool {
    required_labels(spec)
        .iter()
        .all(|(k, v)| labels.get(k) == Some(v))
}

fn fits(spec: &pb::JobSpec, m: &Member) -> bool {
    let r = spec.resources.unwrap_or_default();
    r.gpus <= m.gpus && (m.cpus == 0 || r.cpus <= m.cpus)
}

fn selector_string(spec: &pb::JobSpec) -> String {
    let mut parts: Vec<String> = required_labels(spec)
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    parts.sort();
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Timeouts = Timeouts {
        claimed_ms: 120_000,
        running_stale_ms: 900_000,
        member_stale_ms: 30_000,
    };

    fn hub() -> HubState {
        let mut h = HubState::default();
        for (m, gpu) in [("a", "mi300x"), ("b", "mi355x")] {
            h.register(
                m,
                &pb::RegisterRequest {
                    labels: [(LABEL_GPU_MODEL.to_string(), gpu.to_string())].into(),
                    capacity: Some(pb::Resources {
                        cpus: 32,
                        memory_mb: 0,
                        gpus: 8,
                    }),
                    version: String::new(),
                },
                0,
            );
        }
        h
    }

    fn spec(gpus: i32, gpu_type: &str) -> pb::JobSpec {
        pb::JobSpec {
            user: "alice".into(),
            script: "true".into(),
            gpu_type: gpu_type.into(),
            resources: Some(pb::Resources {
                cpus: 1,
                memory_mb: 0,
                gpus,
            }),
            ..Default::default()
        }
    }

    fn start(h: &mut HubState, m: &str, id: &str, attempt: i32) -> Result<(), HubError> {
        let req = pb::StartRequest {
            job_id: id.into(),
            attempt,
            native_id: "7".into(),
        };
        h.start(m, &req, 2)
    }

    fn finish(h: &mut HubState, m: &str, id: &str, attempt: i32) -> Result<(), HubError> {
        let req = pb::FinishRequest {
            job_id: id.into(),
            attempt,
            ..Default::default()
        };
        h.finish(m, &req, 3)
    }

    #[test]
    fn routing_by_gpu_model_and_target() {
        let mut h = hub();
        let a = h.submit("gw", spec(1, "mi300x"), 0).unwrap();
        let mut s = spec(0, "");
        s.clusters = vec!["b".into()];
        let b = h.submit("gw", s, 0).unwrap();
        let ids = |h: &HubState, m| {
            h.offers(m, 0)
                .unwrap()
                .iter()
                .map(|j| j.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&h, "a"), vec![a.clone()]);
        assert_eq!(ids(&h, "b"), vec![b.clone()]);
    }

    #[test]
    fn one_owner_and_attempt_fencing() {
        let mut h = hub();
        let id = h.submit("gw", spec(1, ""), 0).unwrap();
        let att = h.claim("a", &id, 1).unwrap().attempt;
        assert_eq!(
            h.claim("a", &id, 1).unwrap().attempt,
            att,
            "owner retry keeps the attempt"
        );
        assert!(matches!(h.claim("b", &id, 1), Err(HubError::Lost(_))));
        assert!(matches!(
            start(&mut h, "b", &id, att),
            Err(HubError::Stale(_))
        ));
        start(&mut h, "a", &id, att).unwrap();
        finish(&mut h, "a", &id, att).unwrap();
        finish(&mut h, "a", &id, att).unwrap();
        assert!(matches!(
            finish(&mut h, "a", &id, att + 1),
            Err(HubError::Stale(_))
        ));
        let j = h.to_pb(h.job(&id).unwrap(), T, 4);
        assert_eq!(j.state, pb::JobState::Done as i32);
        assert_eq!(j.native_id, "a/7");
    }

    #[test]
    fn claimed_timeout_requeues_and_fences_old_owner() {
        let mut h = hub();
        let id = h.submit("gw", spec(1, ""), 0).unwrap();
        let old = h.claim("a", &id, 0).unwrap().attempt;
        assert_eq!(h.sweep(T, 120_001), 1);
        let new = h.claim("b", &id, 120_002).unwrap().attempt;
        assert!(new > old);
        assert!(matches!(
            start(&mut h, "a", &id, old),
            Err(HubError::Stale(_))
        ));
        let stop = h
            .heartbeat(
                "a",
                &[pb::RunRef {
                    job_id: id.clone(),
                    attempt: old,
                }],
                120_003,
            )
            .unwrap();
        assert_eq!(stop.len(), 1);
    }

    #[test]
    fn cancel_stops_the_owner() {
        let mut h = hub();
        let id = h.submit("gw", spec(1, ""), 0).unwrap();
        let att = h.claim("a", &id, 0).unwrap().attempt;
        h.cancel(&id, "", 1).unwrap();
        let stop = h
            .heartbeat(
                "a",
                &[pb::RunRef {
                    job_id: id.clone(),
                    attempt: att,
                }],
                2,
            )
            .unwrap();
        assert_eq!(stop[0].reason, "cancelled");
        let j = h.to_pb(h.job(&id).unwrap(), T, 3);
        assert_eq!(
            (j.state, j.member.as_str()),
            (pb::JobState::Cancelled as i32, "a")
        );
    }

    #[test]
    fn release_requeues_only_before_start() {
        let mut h = hub();
        let id = h.submit("gw", spec(1, ""), 0).unwrap();
        let att = h.claim("a", &id, 0).unwrap().attempt;
        let rel = pb::ReleaseRequest {
            job_id: id.clone(),
            attempt: att,
            reason: String::new(),
        };
        h.release("a", &rel, 1).unwrap();
        assert_eq!(h.offers("b", 0).unwrap().len(), 1);
        let att = h.claim("b", &id, 2).unwrap().attempt;
        start(&mut h, "b", &id, att).unwrap();
        let rel = pb::ReleaseRequest {
            job_id: id.clone(),
            attempt: att,
            reason: String::new(),
        };
        assert!(matches!(h.release("b", &rel, 3), Err(HubError::Stale(_))));
    }

    #[test]
    fn idempotent_submit_and_bad_input() {
        let mut h = hub();
        let mut s = spec(0, "");
        s.request_id = "r1".into();
        let a = h.submit("gw", s.clone(), 0).unwrap();
        assert_eq!(h.submit("gw", s, 0).unwrap(), a);
        let mut bad = spec(0, "");
        bad.constraints = vec!["novalue".into()];
        assert!(matches!(h.submit("gw", bad, 0), Err(HubError::Invalid(_))));
        assert!(matches!(
            h.submit("gw", pb::JobSpec::default(), 0),
            Err(HubError::Invalid(_))
        ));
    }

    #[test]
    fn order_is_priority_then_submit() {
        let mut h = hub();
        let mut low = spec(0, "");
        low.priority = 10;
        let mut high = spec(0, "");
        high.priority = 90;
        let l = h.submit("gw", low, 0).unwrap();
        let hi = h.submit("gw", high, 1).unwrap();
        let ids: Vec<_> = h
            .offers("a", 0)
            .unwrap()
            .iter()
            .map(|j| j.id.clone())
            .collect();
        assert_eq!(ids, vec![hi, l]);
    }

    #[test]
    fn wait_reasons() {
        let mut h = hub();
        let none = h.submit("gw", spec(1, "mi999"), 0).unwrap();
        let big = h.submit("gw", spec(16, "mi300x"), 0).unwrap();
        let ok = h.submit("gw", spec(1, "mi300x"), 0).unwrap();
        let reason = |h: &HubState, id: &str, now| h.to_pb(h.job(id).unwrap(), T, now).reason;
        assert_eq!(reason(&h, &none, 1), "no member matches gpu-model=mi999");
        assert!(reason(&h, &big, 1).starts_with("no matching member is large enough"));
        assert_eq!(reason(&h, &ok, 1), "waiting for free capacity on a");
        assert!(reason(&h, &ok, 60_000).starts_with("matching members are not healthy"));
    }

    #[test]
    fn silent_member_loses_running_jobs() {
        let mut h = hub();
        let id = h.submit("gw", spec(1, ""), 0).unwrap();
        let att = h.claim("a", &id, 0).unwrap().attempt;
        start(&mut h, "a", &id, att).unwrap();
        h.heartbeat("b", &[], 900_001).unwrap();
        assert_eq!(h.sweep(T, 900_001), 1);
        assert_eq!(h.offers("b", 0).unwrap().len(), 1);
    }
}

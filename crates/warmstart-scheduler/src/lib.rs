//! Authoritative eligibility gates, objective weight vector, 12-term scoring, reserve math, and
//! zero-token tick scheduling for Warmstart.

pub mod complexity;
pub mod eligibility;
pub mod objective;
pub mod prepaid;
pub mod reserve;
pub mod scheduler;
pub mod scoring;

pub use complexity::{complexity_of, ComplexityInput, ComplexityResult};
pub use prepaid::{
    normalize_prepaid_field, prepaid_denominator, prepaid_evidence, PrepaidEvidenceInput,
    PrepaidKind, PrepaidRawRecord, PrepaidWindowEvidence,
};

pub use eligibility::{
    account_refusal, account_unavailability, check_eligibility, AccountEligibilityInput,
    AccountRefusal, AdapterEligibility, EligibilityPurpose, UnattendedAuthority, WorkerHealth,
    WorkerHealthState, WorkerIdentityCheck, WorkerRole,
};
pub use objective::{
    normalise_objective, policy, preset_of, resolve_objective, weight_formulas_map, weights,
    CostPolicy, VerificationDefault, Weights, DEFAULT_CACHE_TTL_MS, DEFAULT_OBJECTIVE,
};
pub use reserve::{
    evaluate_reserve, remaining_tokens_from, required_reserve, update_rolling_calibration,
    window_pressure, CalibrationSample, RemainingTokens, RequiredReserve, ReserveSession,
    ReserveState, ReserveVerdict, WindowPressure, MIN_CALIBRATION_SAMPLES,
};
pub use scheduler::{
    plan_tick, scheduling_order, select_target, CandidateModelSlot, DispatchChoice, Priority,
    SchedulerSettings, TaskCandidate, TickAction, TickPlan, WorkerCandidate, WorkerRefusal,
    WorkerRefusalKind,
};
pub use scoring::{
    brief_score, fitness_term, format_score, pace_value, price_term, quota_risk_of,
    reuse_tie_break, score_candidate, score_legend, unproven, window_risk, ComplexityBand,
    HeldSessionInfo, PrepaidTermInput, PriceUnit, ScoreBreakdown, ScoreCandidateInput, TermInput,
    INERT_BASIS, MAX_CANDIDATE_MODELS_PER_WORKER, QUOTA_RISK_FLOOR, ROUTE_EPSILON,
    UNPROVEN_PENALTY,
};

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error("{0}")]
    Message(String),
}

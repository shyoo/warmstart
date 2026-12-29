//! Pure domain logic ported from `src/shared/`.
//!
//! Populated in Wave 1 (`quotapace`, `modelclass`, `modeltags`, `modelroutes`, `modelsort`,
//! `routing`, `credits`, `capacity`, `billing`, `workerstatus`, `orchestrator`, and quota
//! helpers from `tasks.ts`).

pub mod billing;
pub mod capacity;
pub mod credits;
pub mod modelclass;
pub mod modelroutes;
pub mod modelsort;
pub mod modeltags;
pub mod orchestrator;
pub mod quotapace;
pub mod recurrence;
pub mod routing;
pub mod smartroute;
pub mod tasks;
pub mod workerstatus;

pub use warmstart_protocol::{
    ModelClass, Objective, ObjectivePreset, QuotaSnapshot, QuotaSource, QuotaWindow, TaskStatus,
};

pub(crate) mod names;
pub mod rules;

pub use rules::{
    classify_geometry, exe_basename, is_ignored_shell_class, normalize_exe_key,
    AuthorizationSource, CatalogGameRule, DetectionDecision, DetectionRules,
    ForegroundWindowSnapshot, GameIdentity, GeometryKind, ModuleProbeStatus, MonitorGeometry,
    ProcessRuntimeIdentity, RectPx, VetoReason, WindowStyleFlags,
};

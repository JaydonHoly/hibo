//! 组合根必须让遵守架构依赖表的下游能够构造调用参数并读取模型错误码。

use agent_runtime::{
    CompactionTrigger, CompletionRequest, FinishKind, Memory, ModelErrorKind, SkillCatalog, TurnCtx,
    TurnError, Usage,
};

#[test]
fn runtime_exports_model_call_boundary_types() {
    fn assert_types(
        _: Option<TurnCtx>,
        _: Option<TurnError>,
        _: Option<ModelErrorKind>,
        _: Option<FinishKind>,
        _: Option<CompactionTrigger>,
        _: Option<Usage>,
        _: Option<CompletionRequest>,
        _: Option<&dyn Memory>,
        _: Option<&dyn SkillCatalog>,
    ) {
    }
    assert_types(None, None, None, None, None, None, None, None, None);
    assert_eq!(ModelErrorKind::RateLimited.code(), "rate_limited");
    assert_ne!(FinishKind::Normal, FinishKind::Truncated);
}

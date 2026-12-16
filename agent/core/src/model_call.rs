//! 模型调用的统一计量入口。所有调用方都经这里记录 usage 与上下文校准。

use crate::{Deps, ModelError, ModelRequest, ModelResponse};

pub(crate) async fn invoke_model(
    deps: &Deps,
    request: ModelRequest<'_>,
    estimated_input_tokens: u64,
) -> Result<ModelResponse, ModelError> {
    let response = match &deps.delta {
        Some(sink) => deps.model.complete_stream(request, sink.as_ref()).await?,
        None => deps.model.complete(request).await?,
    };
    if let Some(usage) = response.usage {
        deps.meter
            .record(estimated_input_tokens.max(1), usage.input_tokens);
        tracing::debug!(
            event = "context.usage",
            turn_id = %request.turn_id,
            step = request.step,
            purpose = request.purpose.as_str(),
            estimated = estimated_input_tokens,
            input_tokens = usage.input_tokens,
            output_tokens = usage.output_tokens,
            ratio = deps.meter.ratio()
        );
    }
    Ok(response)
}

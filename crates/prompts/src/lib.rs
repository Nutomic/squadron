pub mod fallback;
pub mod preamble;
pub mod roles;
pub mod schema;

pub use fallback::{template_case_prompt, template_variants};
pub use preamble::{
    data_block, data_rule, neutralize_data_closers, preamble, DATA_RULE, PREAMBLE_TEMPLATE,
    PROSE_DATA_RULE, PROSE_REPORT_RULE,
};
pub use roles::{
    decompose_prompt, diversity_prompt, impl_prompt_with_constraints, implementer_case_prompt,
    implementer_prompt, judge_prompt, planning_first_rule, retry_prompt, revision_prompt,
    revision_prompt_from_report, revision_prompt_with_plan, validator_prompt, Prompt, RetryFailure,
    CASE_CONSTRAINTS_LINE, IMPLEMENTER_SITE_CONSTRAINTS, RETRY_INSTRUCTIONS, REVISION_INSTRUCTIONS,
};
pub use schema::{
    findings_repeat, gate, gate_and_scan_injections, gate_with_options, injection_markers, parse,
    parse_validator_report, sentence_count, CaseFulfillment, CaseFulfillmentState, DecomposeCase,
    DecomposeOutput, DiversityOutput, GateOptions, ImplementerOutput, JudgeOutput,
    LaneJudgeContext, LaneJudgeReport, Role, SchemaError, TextOrList, ValidatorOutput, Variant,
    Verdict,
};

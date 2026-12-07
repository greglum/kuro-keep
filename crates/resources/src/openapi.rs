//! This crate's routes in the OpenAPI documents: the operator surface (`/api/v1/*`) and the app
//! surface (`/_mw/api/v1/*`). The server crate merges the crates and serves both.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::admin_connections::list,
        crate::admin_connections::create,
        crate::admin_connections::patch,
        crate::admin_connections::test,
        crate::admin_overview::get,
        crate::admin_request_detail::get,
        crate::admin_mcp_upstreams::list,
        crate::admin_mcp_upstreams::create,
        crate::admin_mcp_upstreams::patch,
        crate::admin_mcp_upstreams::remove,
        crate::mcp_discovery::discover,
        crate::mcp_discovery::sync,
        crate::admin_mcp_tools::list,
        crate::admin_mcp_tools::approve,
        crate::admin_mcp_tools::approve_many,
        crate::admin_mcp_grants::list,
        crate::admin_mcp_grants::grant,
        crate::admin_mcp_grants::revoke,
        crate::admin_resources::list,
        crate::admin_resources::create,
        crate::admin_resources::patch,
        crate::admin_resources::revise,
        crate::admin_resources::corpora,
        crate::ingest::list_documents,
        crate::ingest::upsert_document,
        crate::ingest::delete_document,
        crate::capabilities::admin,
        crate::admin_sql::browse,
        crate::admin_sql::dry_run,
        crate::admin_corpus::list,
        crate::admin_corpus::grant,
        crate::admin_corpus::revoke,
        crate::admin_ledger::requests,
        crate::admin_export::export_requests,
        crate::admin_ledger::usage,
        crate::admin_ledger::get_budget,
        crate::admin_ledger::put_budget,
        crate::admin_principal_budgets::list,
        crate::admin_principal_budgets::put,
        crate::admin_principal_budgets::remove,
        crate::admin_ledger::operations,
        crate::admin_ledger::reconcile,
        crate::guardrails::admin::list,
        crate::guardrails::admin::create,
        crate::guardrails::admin::update,
        crate::guardrails::admin::remove,
        crate::guardrails::admin::evaluate,
        crate::guardrails::admin::hits,
        crate::guardrails::admin::locks,
        crate::guardrails::admin::clear_lock,
        crate::prompts::admin::list,
        crate::prompts::admin::create,
        crate::prompts::admin::get,
        crate::prompts::admin::revise,
        crate::prompts::admin::update,
        crate::prompts::admin::remove,
        crate::prompts::admin::render,
        crate::routing::admin::list,
        crate::routing::admin::create,
        crate::routing::admin::update,
        crate::routing::admin::remove,
        crate::metrics::breakdown,
        crate::metrics::prometheus,
    ),
    components(schemas(
        crate::admin_request_detail::RequestDetailResponse,
        crate::admin_request_detail::RequestAttemptDetail,
        crate::admin_request_detail::LedgerDetail,
        crate::admin_request_detail::GuardrailHitDetail,
        crate::admin_overview::AdminOverviewResponse,
        crate::admin_overview::UnresolvedOverview,
        crate::admin_overview::GuardrailOverview,
        crate::admin_overview::GatewayOverview,
        crate::admin_overview::AppOverview,
        crate::admin_overview::BudgetWarning,
        crate::admin_overview::TrafficOverview,
        crate::connection::probe::ConnectionTestResponse,
    ))
)]
struct Operator;

#[derive(OpenApi)]
#[openapi(paths(
    crate::app_api::app_info,
    crate::prompts::runtime::list_app,
    crate::prompts::runtime::render_app,
    crate::app_api::sql,
    crate::search::handler,
    crate::search::query,
    crate::generate::handler,
    crate::embed::handler,
    crate::decide::handler,
    crate::threads::list,
    crate::threads::create,
    crate::threads::remove_all,
    crate::threads::get,
    crate::threads::update,
    crate::threads::remove,
    crate::threads::turn::turn,
    crate::app_api::request_status,
    crate::app_api::usage,
))]
struct App;

/// Operator routes (`/api/v1/*`) served by this crate.
pub fn operator() -> utoipa::openapi::OpenApi {
    Operator::openapi()
}

/// App routes (`/_mw/api/v1/*`) served by this crate.
pub fn app() -> utoipa::openapi::OpenApi {
    App::openapi()
}

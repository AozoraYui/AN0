pub mod browser;
pub mod ssrf;
pub mod weather;
pub mod web_evidence;
pub mod web_fetch;
pub mod web_search;

pub use browser::{
    BrowserPageOutput, BrowserPageRequest, BrowserRunOutcome, LocalBrowserConfig, LocalBrowserPool,
    resolve_chrome_executable_path,
};
pub use ssrf::{
    DEFAULT_MAX_RESPONSE_BYTES, DnsLookup, FetchOptions, HttpResponseData, NetError,
    SystemDnsLookup, TransportFailureClass, TransportFailureCode, WebFetchTargetInfo,
    assert_public_url, classify_transport_failure, classify_web_fetch_target,
    decode_response_buffer, fetch_http_manual_redirects, get_configured_private_network_origins,
    is_cloud_metadata_hostname, is_cloud_metadata_ip, is_configured_private_network_url,
    is_private_hostname, is_private_ip, resolve_public_url,
};
pub use weather::{is_latin_city_name, query_weather};
pub use web_evidence::{
    AssessedFetchedContent, AssessedSearchCandidate, AssessedSearchResults, SourceAuthority,
    UrlClassification, WebEvidenceGuardOutcome, WebEvidenceState, WebResearchRequirements,
    apply_web_evidence_fallback, assess_fetched_content, assess_search_results,
    build_web_evidence_correction_hint, build_web_evidence_fallback_reply,
    build_web_evidence_fingerprint, build_web_research_requirements, classify_web_url,
    evaluate_web_evidence_reply_guard, extract_research_scope_terms,
    format_web_evidence_ledger_text, get_official_search_domains, get_web_source_authority,
    has_explicit_terminal_web_block_response, has_explicit_web_uncertainty,
    has_insufficient_web_evidence_for_requirements, has_media_or_source_caveat,
    has_overconfident_low_evidence_answer, has_unsupported_web_research_claim,
    is_likely_authoritative_web_domain, is_sensitive_person_research, normalize_web_url_key,
    score_web_source_candidate, select_diverse_auto_fetch_candidates, update_web_evidence_state,
};
pub use web_fetch::{
    GiteaApiPlan, HtmlToTextOptions, SlicedWebContent, WebFetchClient, WebFetchExecuteArgs,
    WebFetchExecuteContext, decode_html_entities, detect_gitea_html, format_web_fetch_tool_result,
    html_to_text, is_likely_bot_wall, is_likely_shell_html, normalize_plain_text,
    resolve_gitea_api_plan, resolve_github_api_plan, slice_or_search_web_content,
};
pub use web_search::{
    NormalizedSearchProvider, SearchEngineStatus, SearchHealthManager, SearchResultItem,
    VerifiedImageItem, WebSearchClient, WebSearchExecuteArgs, WebSearchExecuteContext,
    WebSearchOutcome, decode_bing_redirect_url, decode_toutiao_redirect_url,
    extract_page_image_urls, filter_relevant_search_results, format_web_search_tool_result,
    is_search_anti_bot_page, normalize_search_provider_configs, normalize_web_search_queries,
    parse_baidu_search_results, parse_bing_image_results, parse_bing_search_results,
    parse_so360_image_results, parse_so360_search_results, parse_sogou_search_results,
    parse_yahoo_search_results, score_search_result_relevance,
};

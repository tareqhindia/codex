use super::*;
use pretty_assertions::assert_eq;

fn responses_manager(
    cache: Arc<TestModelsCache>,
    responses: Vec<CoreResult<Vec<ModelInfo>>>,
) -> (OpenAiModelsManager, Arc<TestModelsEndpoint>) {
    let endpoint = Arc::new(TestModelsEndpoint {
        supports_responses_model_catalog: true,
        responses: Mutex::new(responses.into()),
        etag: Some("provider-etag".to_string()),
        ..TestModelsEndpoint::default()
    });
    let manager =
        OpenAiModelsManager::new_with_cache(cache, endpoint.clone(), /*auth_manager*/ None)
            .with_provider_catalog();
    (manager, endpoint)
}

#[tokio::test]
async fn provider_selection_external_catalog_refreshes_after_cached_catalog_exists() {
    let old = remote_model("old-model", "Old", /*priority*/ 0);
    let new = remote_model("new-model", "New", /*priority*/ 0);
    let (manager, endpoint) = responses_manager(
        Arc::new(TestModelsCache::default()),
        vec![Ok(vec![old.clone()]), Ok(vec![new.clone()])],
    );
    for expected in [old, new] {
        assert_eq!(
            manager
                .raw_model_catalog(
                    RefreshStrategy::OnlineIfUncached,
                    DEFAULT_HTTP_CLIENT_FACTORY
                )
                .await
                .models,
            vec![expected]
        );
    }
    assert_eq!(endpoint.fetch_count(), 2);
}

#[tokio::test]
async fn provider_selection_external_failure_clears_only_that_providers_old_catalog() {
    let revoked = remote_model("old-model", "Previously authorized", /*priority*/ 0);
    let allowed = remote_model("other-model", "Other provider", /*priority*/ 0);
    let cache = Arc::new(TestModelsCache::default());
    for error in [
        catalog_http_error(/*status*/ 503),
        CodexErr::Fatal("catalog error".to_string()),
    ] {
        let (first, first_endpoint) =
            responses_manager(cache.clone(), vec![Ok(vec![revoked.clone()]), Err(error)]);
        let (second, _) = responses_manager(cache.clone(), vec![Ok(vec![allowed.clone()])]);
        for manager in [&first, &second] {
            manager
                .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
                .await
                .expect("initial authorized discovery must succeed");
        }
        assert_eq!(first.get_remote_models().await, vec![revoked.clone()]);
        assert_eq!(
            first
                .raw_model_catalog(
                    RefreshStrategy::OnlineIfUncached,
                    DEFAULT_HTTP_CLIENT_FACTORY
                )
                .await,
            ModelsResponse::default()
        );
        assert!(first.get_remote_models().await.is_empty());
        assert!(first.refreshed_model_catalog().is_none());
        assert_eq!(second.get_remote_models().await, vec![allowed.clone()]);
        assert_eq!(first_endpoint.fetch_count(), 2);
    }
}

#[tokio::test]
async fn provider_selection_external_catalog_cannot_read_or_replace_the_shared_cache() {
    let cache = Arc::new(TestModelsCache::default());
    let shared = remote_model("shared-model", "Native cache model", /*priority*/ 0);
    let native = OpenAiModelsManager::new_with_cache(
        cache.clone(),
        TestModelsEndpoint::with_command_auth(vec![Ok(vec![shared.clone()])]),
        /*auth_manager*/ None,
    );
    native
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("native cache should warm");
    for slug in ["alpha-model", "beta-model"] {
        let model = remote_model(slug, slug, /*priority*/ 0);
        let (manager, endpoint) = responses_manager(cache.clone(), vec![Ok(vec![model.clone()])]);
        assert_eq!(
            manager
                .raw_model_catalog(
                    RefreshStrategy::OnlineIfUncached,
                    DEFAULT_HTTP_CLIENT_FACTORY
                )
                .await
                .models,
            vec![model]
        );
        assert_eq!(endpoint.fetch_count(), 1);
    }
    let stored = cache.stored_entries();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].models, vec![shared]);
}

#[tokio::test]
async fn provider_selection_external_offline_never_reuses_cached_authorization_list() {
    let model = remote_model("memory-model", "Previously authorized", /*priority*/ 0);
    let (manager, endpoint) = responses_manager(
        Arc::new(TestModelsCache::default()),
        vec![Ok(vec![model.clone()])],
    );
    manager
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("initial authorized discovery should succeed");
    assert_eq!(manager.get_remote_models().await, vec![model]);
    assert_eq!(
        manager
            .raw_model_catalog(RefreshStrategy::Offline, DEFAULT_HTTP_CLIENT_FACTORY)
            .await,
        ModelsResponse::default()
    );
    assert!(manager.get_remote_models().await.is_empty());
    assert!(manager.refreshed_model_catalog().is_none());
    assert_eq!(endpoint.fetch_count(), 1);
}

#[tokio::test]
async fn provider_selection_external_catalog_refetches_on_matching_etag() {
    let old = remote_model("old-model", "Old", /*priority*/ 0);
    let new = remote_model("new-model", "New", /*priority*/ 0);
    let (manager, endpoint) = responses_manager(
        Arc::new(TestModelsCache::default()),
        vec![Ok(vec![old]), Ok(vec![new.clone()])],
    );
    manager
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("initial authorized discovery should succeed");
    manager
        .refresh_if_new_etag("provider-etag".to_string(), DEFAULT_HTTP_CLIENT_FACTORY)
        .await;
    assert_eq!(manager.get_remote_models().await, vec![new]);
    manager
        .refresh_after_auth_change(DEFAULT_HTTP_CLIENT_FACTORY)
        .await;
    assert_eq!(
        endpoint.fetch_count(),
        2,
        "unchanged credentials should not fetch on turn entry"
    );
}

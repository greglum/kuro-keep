use jsonwebtoken::DecodingKey;
use tokio::sync::watch;

use super::{
    ApiError, Arc, Cache, Discovery, Duration, Instant, JwkSet, Mutex, Oidc, sign_in_failed,
    validate_endpoint_url,
};

pub(super) const JWKS_TTL: Duration = Duration::from_secs(3600);
pub(super) const JWKS_REFETCH_GAP: Duration = Duration::from_secs(30);

pub(super) type JwksInflight = watch::Sender<Option<Result<JwkSet, ApiError>>>;

struct JwksRefreshGuard<'a> {
    cache: &'a Mutex<Cache>,
    tx: Option<Arc<JwksInflight>>,
}

impl JwksRefreshGuard<'_> {
    fn clear_inflight(cache: &mut Cache, tx: &Arc<JwksInflight>) {
        if cache
            .jwks_inflight
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, tx))
        {
            cache.jwks_inflight = None;
        }
    }

    fn finish(mut self, res: &Result<JwkSet, ApiError>, now: Instant) {
        if let Some(tx) = self.tx.take() {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            match res {
                Ok(set) => {
                    cache.jwks = Some((set.clone(), now));
                    cache.jwks_miss_failure = None;
                }
                Err(err) => {
                    let has_fresh = cache
                        .jwks
                        .as_ref()
                        .is_some_and(|(_, at)| now.saturating_duration_since(*at) < JWKS_TTL);
                    cache.jwks_miss_failure = has_fresh.then(|| (now, err.clone()));
                }
            }
            Self::clear_inflight(&mut cache, &tx);
            let _ = tx.send(Some(res.clone()));
        }
    }
}

impl Drop for JwksRefreshGuard<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            Self::clear_inflight(&mut cache, &tx);
        }
    }
}

impl Oidc {
    pub(super) async fn key_for(&self, d: &Discovery, kid: Option<&str>) -> Result<DecodingKey, ApiError> {
        self.key_for_with_clock(d, kid, Instant::now).await
    }

    #[cfg(test)]
    pub(super) async fn key_for_at(
        &self,
        d: &Discovery,
        kid: Option<&str>,
        now: Instant,
    ) -> Result<DecodingKey, ApiError> {
        self.key_for_with_clock(d, kid, || now).await
    }

    pub(super) async fn key_for_with_clock(
        &self,
        d: &Discovery,
        kid: Option<&str>,
        mut clock: impl FnMut() -> Instant,
    ) -> Result<DecodingKey, ApiError> {
        let jwks_url = validate_endpoint_url(&d.jwks_uri, self.allow_http_endpoints)?;
        let find = |set: &JwkSet| match kid {
            Some(k) => set.find(k).cloned(),
            None if set.keys.len() == 1 => set.keys.first().cloned(),
            None => None,
        };
        let set = loop {
            enum NextStep {
                Wait(watch::Receiver<Option<Result<JwkSet, ApiError>>>),
                Fetch(Arc<JwksInflight>),
            }
            let step = {
                let now = clock();
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let cached_fresh = cache
                    .jwks
                    .as_ref()
                    .filter(|(_, at)| now.saturating_duration_since(*at) < JWKS_TTL);
                if let Some(j) = cached_fresh.and_then(|(set, _)| find(set)) {
                    drop(cache);
                    return DecodingKey::from_jwk(&j).map_err(|_| sign_in_failed());
                }
                if let Some(tx) = cache.jwks_inflight.as_ref() {
                    NextStep::Wait(tx.subscribe())
                } else if cached_fresh
                    .is_some_and(|(_, at)| now.saturating_duration_since(*at) < JWKS_REFETCH_GAP)
                {
                    // Valid fresh keys exist and were fetched recently; do not hammer the IdP for bogus kids.
                    return Err(sign_in_failed());
                } else if cached_fresh.is_some()
                    && let Some((failed_at, err)) = cache.jwks_miss_failure.as_ref()
                    && now.saturating_duration_since(*failed_at) < JWKS_REFETCH_GAP
                {
                    return Err(err.clone());
                } else {
                    let (tx, _) = watch::channel(None);
                    let tx = Arc::new(tx);
                    cache.jwks_inflight = Some(Arc::clone(&tx));
                    NextStep::Fetch(tx)
                }
            };
            match step {
                NextStep::Wait(mut rx) => {
                    if let Ok(guard_ref) = rx.wait_for(Option::is_some).await
                        && let Some(res) = guard_ref.as_ref().cloned()
                    {
                        break res?;
                    }
                    // The inflight fetch was dropped before completing; retry.
                }
                NextStep::Fetch(tx) => {
                    let guard = JwksRefreshGuard {
                        cache: &self.cache,
                        tx: Some(tx),
                    };
                    let res: Result<JwkSet, ApiError> = self.get_json(jwks_url.as_str()).await;
                    guard.finish(&res, clock());
                    break res?;
                }
            }
        };
        let jwk = find(&set).ok_or_else(sign_in_failed)?;
        DecodingKey::from_jwk(&jwk).map_err(|_| sign_in_failed())
    }
}

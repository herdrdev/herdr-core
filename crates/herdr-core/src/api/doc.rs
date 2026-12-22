use super::*;

pub(super) async fn doc_get(core: Ctx<'_>, p: DocGetParams) -> Result<DocGetResult, RpcError> {
    crate::addr::check_name(&p.name)?;
    let doc = core.lock().docs.get(&p.name).cloned();
    Ok(doc.map(|doc| (*doc).clone()).unwrap_or_default())
}

pub(super) async fn doc_set(core: Ctx<'_>, p: DocSetParams) -> Result<DocSetResult, RpcError> {
    crate::addr::check_name(&p.name)?;
    if serde_json::to_vec(&p.value).map_err(|e| RpcError::invalid_params(e.to_string()))?.len() > 1024 * 1024 {
        return Err(RpcError::invalid_params("document exceeds 1 MiB of JSON"));
    }
    let version = {
        let mut st = core.lock();
        let name = p.name;
        let current = st.docs.get(&name).map_or(0, |d| d.version);
        if p.version != current {
            return Err(RpcError::new(
                "conflict",
                format!("document {name:?} is at version {current}, not {}", p.version),
                "read doc.get and retry with its version",
            ));
        }
        let version = current.checked_add(1).ok_or_else(|| RpcError::internal("document version exhausted"))?;
        st.docs.insert(name.clone(), std::sync::Arc::new(DocGetResult { value: p.value, version }));
        core.save_docs(&st);
        core.doc_event(&mut st, &name, json!({"name": name, "version": version}), None);
        version
    };
    // The reply still means "on disk", but the write and its fsync run without the state lock.
    core.flush_docs().await?;
    Ok(DocSetResult { version })
}

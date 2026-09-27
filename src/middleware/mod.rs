pub mod auth;

pub async fn request_context(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let request_id = axum::http::HeaderValue::from_str(&uuid::Uuid::new_v4().to_string()).unwrap();
    request
        .headers_mut()
        .insert("x-request-id", request_id.clone());
    let mut response = next.run(request).await;
    response.headers_mut().insert("x-request-id", request_id);
    response
}

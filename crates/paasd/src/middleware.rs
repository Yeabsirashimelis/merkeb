use actix_web::{
    body::EitherBody,
    dev::{ServiceRequest, ServiceResponse, Transform, Service},
    Error, HttpMessage, HttpResponse,
};
use futures::future::{ok, LocalBoxFuture, Ready};
use std::rc::Rc;

use crate::auth::{extract_claims, Claims};

/// Authentication middleware that validates JWT tokens on protected requests.
/// Skips authentication for /auth/* routes (login, register).
pub struct AuthMiddleware;

impl<S, B> Transform<S, ServiceRequest> for AuthMiddleware
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Transform = AuthMiddlewareService<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(AuthMiddlewareService {
            service: Rc::new(service),
        })
    }
}

pub struct AuthMiddlewareService<S> {
    service: Rc<S>,
}

impl<S, B> Service<ServiceRequest> for AuthMiddlewareService<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &self,
        ctx: &mut core::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.service.poll_ready(ctx)
    }

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let service = Rc::clone(&self.service);

        Box::pin(async move {
            // Skip authentication for auth routes, internal agent routes, and agent API key routes
            let path = req.path();
            if path.starts_with("/auth/")
                || path.starts_with("/internal/")
                || path == "/agents/register"
                || (path.starts_with("/agents/") && path.ends_with("/heartbeat"))
            {
                let res = service.call(req).await?;
                return Ok(res.map_into_left_body());
            }

            // Validate the token and extract claims
            match extract_claims(&req) {
                Ok(claims) => {
                    // Store claims in request extensions for handlers to access
                    req.extensions_mut().insert(claims);
                    let res = service.call(req).await?;
                    Ok(res.map_into_left_body())
                }
                Err(e) => {
                    let response = HttpResponse::Unauthorized()
                        .body(e.to_string());
                    Ok(req.into_response(response).map_into_right_body())
                }
            }
        })
    }
}

/// Extension trait to get claims from request
#[allow(dead_code)]
pub trait RequestExt {
    fn get_user_id(&self) -> Option<uuid::Uuid>;
    fn get_claims(&self) -> Option<Claims>;
}

impl RequestExt for actix_web::HttpRequest {
    fn get_user_id(&self) -> Option<uuid::Uuid> {
        self.extensions().get::<Claims>().map(|c| c.sub)
    }

    fn get_claims(&self) -> Option<Claims> {
        self.extensions().get::<Claims>().cloned()
    }
}

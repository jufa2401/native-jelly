//! Keeps a user-initiated Jellyfin operation bound to the sign-in that admitted it.
//! Each request checks the live server slot and sends the captured credential.
use super::api::Jf;
use crate::catalog::{self, Client, ServerId};
use crate::http::Method;

pub(super) enum RequestError {
    Changed,
    Refused,
    Unavailable,
}

pub(super) struct SignedIn {
    client: &'static Client,
    jf: Jf<'static>,
    generation: u32,
    auth: String,
    pub user: String,
}

impl SignedIn {
    pub fn capture(sid: ServerId) -> Result<Self, RequestError> {
        let client = catalog::client_for(sid).ok_or(RequestError::Changed)?;
        let generation = client.token_gen();
        let viewer = super::store::current().ok_or(RequestError::Changed)?;
        if viewer.server != client.origin().server_url()
            || viewer.user_id.is_empty()
            || viewer.token.is_empty()
            || viewer.token != client.current_token()
        {
            return Err(RequestError::Changed);
        }
        let jf = client.jf().ok_or(RequestError::Unavailable)?;
        let auth = super::url::authorization(&jf.identity(), &viewer.token);
        Ok(Self {
            client,
            jf,
            generation,
            auth,
            user: viewer.user_id,
        })
    }

    pub(super) fn binding(&self) -> (u32, u32) {
        (self.client.instance_gen(), self.generation)
    }

    pub(super) fn is_current(&self) -> bool {
        catalog::current_server() == self.client.id()
            && catalog::client_for(self.client.id()).is_some_and(|c| (c.instance_gen(), c.token_gen()) == self.binding())
    }

    pub fn send(&self, method: Method, path: &str, body: Option<&[u8]>) -> Result<Vec<u8>, RequestError> {
        if !self.is_current() {
            return Err(RequestError::Changed);
        }
        let reply = self
            .jf
            .send_as(&self.auth, path, method, body)
            .ok_or(RequestError::Unavailable)?;
        if !self.is_current() {
            return Err(RequestError::Changed);
        }
        match reply.status {
            200..=299 => Ok(reply.body),
            401 | 403 => Err(RequestError::Refused),
            _ => Err(RequestError::Unavailable),
        }
    }
}

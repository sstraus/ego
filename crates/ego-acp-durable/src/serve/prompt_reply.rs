//! Wire replies for the shared v1 and v2 prompt admission path.
use super::*;
use futures::future::BoxFuture;

pub(crate) type PromptHandler = Arc<
    dyn Fn(
            v1::PromptRequest,
            PromptReply,
            ConnectionTo<Client>,
        ) -> BoxFuture<'static, Result<(), Error>>
        + Send
        + Sync,
>;

pub(crate) enum PromptReply {
    Wire(Responder<v1::PromptResponse>),
    /// A v2 `session/prompt`: answered at insertion, ended on `state_update`.
    V2(super::v2_turn::V2Reply),
}
impl PromptReply {
    pub fn command(&self) -> String {
        match self {
            Self::Wire(reply) => {
                serde_json::to_string(reply.id()).expect("request id is serializable")
            }
            Self::V2(reply) => reply.command(),
        }
    }
    pub fn is_v2(&self) -> bool {
        matches!(self, Self::V2(_))
    }
    /// The digest the run's receipt keeps for this prompt.
    pub fn digest(&self, request: &v1::PromptRequest) -> Result<RequestDigest, RunError> {
        match self {
            Self::V2(reply) => reply.digest(request),
            Self::Wire(_) => RequestDigest::of(request),
        }
    }
    /// Answer a prompt that ended without a run. A v2 prompt is answered at
    /// insertion only, so one that ends before it was inserted is refused as
    /// cancelled.
    pub fn respond(self, response: v1::PromptResponse) -> Result<(), Error> {
        match self {
            Self::V2(reply) => reply.refuse(Error::request_cancelled()),
            Self::Wire(reply) => reply.respond(response),
        }
    }
    pub fn respond_with_error(self, error: Error) -> Result<(), Error> {
        match self {
            Self::V2(reply) => reply.refuse(error),
            Self::Wire(reply) => reply.respond_with_error(error),
        }
    }
}

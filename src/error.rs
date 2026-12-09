/// A failure with what rad carry was doing when it happened.
#[derive(Debug, thiserror::Error)]
#[error("{context}: {source}")]
pub struct Error {
    context: String,
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl Error {
    pub fn msg(context: impl Into<String>, message: impl Into<String>) -> Self {
        let message: String = message.into();
        Self {
            context: context.into(),
            source: message.into(),
        }
    }
}

pub trait Context<T> {
    fn context(self, context: impl Into<String>) -> Result<T, Error>;
}

impl<T, E> Context<T> for Result<T, E>
where
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    fn context(self, context: impl Into<String>) -> Result<T, Error> {
        self.map_err(|source| Error {
            context: context.into(),
            source: source.into(),
        })
    }
}

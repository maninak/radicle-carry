/// A failure with what rad carry was doing when it happened.
#[derive(Debug, thiserror::Error)]
#[error("{context}{source}")]
pub struct Error {
    /// Ends in `: `, or is empty when the message says it all.
    context: String,
    source: Box<dyn std::error::Error + Send + Sync>,
    /// Nothing failed, and time alone may clear it.
    pub is_wait: bool,
}

impl Error {
    pub fn msg(context: impl Into<String>, message: impl Into<String>) -> Self {
        let message: String = message.into();
        Self {
            context: format!("{}: ", context.into()),
            source: message.into(),
            is_wait: false,
        }
    }

    /// A refusal that needs no word on what rad carry was doing.
    pub fn refusal(message: impl Into<String>) -> Self {
        let message: String = message.into();
        Self {
            context: String::new(),
            source: message.into(),
            is_wait: false,
        }
    }

    /// A refusal that only waits for a seed to answer.
    pub fn wait(message: impl Into<String>) -> Self {
        Self {
            is_wait: true,
            ..Self::refusal(message)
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
            context: format!("{}: ", context.into()),
            source: source.into(),
            is_wait: false,
        })
    }
}

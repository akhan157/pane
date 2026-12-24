use anyhow::{Result, bail};

pub struct Recording;

impl Recording {
    pub fn start(_target: Option<&str>, _: impl FnMut(&[f32]) + Send + 'static) -> Result<Self> {
        bail!("this system is not supported yet")
    }
}

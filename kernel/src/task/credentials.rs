use alloc::sync::Arc;

use axerrno::{AxError, AxResult};

#[derive(Clone, Copy, Default)]
pub(crate) struct Ids {
    pub real: u32,
    pub effective: u32,
    pub saved: u32,
}

impl Ids {
    pub fn set(&mut self, id: u32, privileged: bool) -> AxResult {
        if id == u32::MAX {
            return Err(AxError::InvalidInput);
        }
        if privileged {
            *self = Self {
                real: id,
                effective: id,
                saved: id,
            };
        } else if id == self.real || id == self.saved {
            self.effective = id;
        } else {
            return Err(AxError::OperationNotPermitted);
        }
        Ok(())
    }

    pub fn set_res(&mut self, real: u32, effective: u32, saved: u32, privileged: bool) -> AxResult {
        let allowed = [u32::MAX, self.real, self.effective, self.saved];
        if !privileged
            && [real, effective, saved]
                .iter()
                .any(|id| !allowed.contains(id))
        {
            return Err(AxError::OperationNotPermitted);
        }
        if real != u32::MAX {
            self.real = real;
        }
        if effective != u32::MAX {
            self.effective = effective;
        }
        if saved != u32::MAX {
            self.saved = saved;
        }
        Ok(())
    }

    pub fn set_re(&mut self, real: u32, effective: u32, privileged: bool) -> AxResult {
        if !privileged && real != u32::MAX && real != self.real && real != self.effective {
            return Err(AxError::OperationNotPermitted);
        }
        let update_saved = real != u32::MAX || (effective != u32::MAX && effective != self.real);
        self.set_res(real, effective, u32::MAX, privileged)?;
        if update_saved {
            self.saved = self.effective;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Credentials {
    pub uid: Ids,
    pub gid: Ids,
    pub groups: Arc<[u32]>,
}

impl Default for Credentials {
    fn default() -> Self {
        Self {
            uid: Ids::default(),
            gid: Ids::default(),
            groups: Arc::from([0]),
        }
    }
}

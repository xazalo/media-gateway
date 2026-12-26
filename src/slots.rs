//! Plazas simultáneas por usuario, para que nadie ocupe solo las de todos.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

pub struct PerUserSlots {
    max: usize,
    users: Mutex<BTreeMap<Uuid, Arc<Semaphore>>>,
}

impl PerUserSlots {
    pub const fn new(max: usize) -> Self {
        Self {
            max,
            users: Mutex::new(BTreeMap::new()),
        }
    }

    /// Espera una plaza de `user`; `None` si no se libera ninguna a tiempo.
    pub async fn acquire(&self, user: Uuid, wait: Duration) -> Option<OwnedSemaphorePermit> {
        let slots = {
            let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
            // Cada plaza ocupada o en espera guarda un `Arc`: con uno solo, el
            // del mapa, ese usuario ya no tiene nada en curso.
            users.retain(|_, slots| Arc::strong_count(slots) > 1);
            users
                .entry(user)
                .or_insert_with(|| Arc::new(Semaphore::new(self.max)))
                .clone()
        };
        tokio::time::timeout(wait, slots.acquire_owned())
            .await
            .ok()?
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn one_user_cannot_take_the_slots_of_another() {
        let slots = PerUserSlots::new(2);
        let (one, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let wait = Duration::from_secs(5);
        let first = slots.acquire(one, wait).await.unwrap();
        let _second = slots.acquire(one, wait).await.unwrap();
        assert!(slots.acquire(one, wait).await.is_none());
        assert!(slots.acquire(other, wait).await.is_some());
        drop(first);
        assert!(slots.acquire(one, wait).await.is_some());
        // Quien ya no tiene nada en curso no se queda en memoria.
        assert_eq!(slots.users.lock().unwrap().len(), 1);
    }
}

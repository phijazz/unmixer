//! Parameters shared between the interface and the audio threads.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

const R: Ordering = Ordering::Relaxed;

/// Taille de tampon demandée aux périphériques (réglage « Latence »), en trames.
pub static BUFFER_FRAMES: AtomicU32 = AtomicU32::new(256);
/// Vrai si au moins une tranche est en solo (calculé par l'UI).
pub static ANY_SOLO: AtomicBool = AtomicBool::new(false);

pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(R))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), R)
    }
    /// Valable pour des valeurs >= 0 (l'ordre des bits suit l'ordre des flottants).
    pub fn raise(&self, v: f32) {
        self.0.fetch_max(v.to_bits(), R);
    }
    pub fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, R))
    }
}

/// Paramètres d'une tranche ou d'un bus, écrits par l'UI, lus par les threads audio.
pub struct StripParams {
    pub gain: AtomicF32,
    pub pan: AtomicF32,
    pub mute: AtomicBool,
    pub solo: AtomicBool,
    /// Masque des bus vers lesquels la tranche envoie (bit i = bus d'indice i).
    pub sends: AtomicU32,
    pub peak_l: AtomicF32,
    pub peak_r: AtomicF32,
}

impl StripParams {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            gain: AtomicF32::new(1.0),
            pan: AtomicF32::new(0.0),
            mute: AtomicBool::new(false),
            solo: AtomicBool::new(false),
            sends: AtomicU32::new(0),
            peak_l: AtomicF32::new(0.0),
            peak_r: AtomicF32::new(0.0),
        })
    }
}

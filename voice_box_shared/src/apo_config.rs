//! Machine-wide APO configuration, stored as JSON in the registry for the GUI and APO.

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::ERROR_FILE_NOT_FOUND,
        System::Registry::{
            HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
        },
    },
    core::HSTRING,
};

/// Under HKEY_LOCAL_MACHINE, which the audio engine's service account can read and watch.
pub const APO_CONFIG_KEY: &str = r"SOFTWARE\VoiceBox";
const APO_CONFIG_VALUE: &str = "ApoConfig";
pub const MAX_EFFECT_CARDS: usize = 32;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApoConfig {
    pub effects: Vec<EffectCard>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingChange {
    Unchanged,
    UpdateParameters,
    Rebuild,
}

impl Default for ApoConfig {
    fn default() -> Self {
        Self {
            effects: vec![
                EffectCard {
                    enabled: false,
                    effect: Effect::Gain { db: GainDb::new(0) },
                },
                EffectCard {
                    enabled: false,
                    effect: Effect::Eq {
                        settings: EqSettings::FLAT,
                    },
                },
                EffectCard {
                    enabled: false,
                    effect: Effect::Denoise {
                        strength: NoiseReductionDb::new(24),
                    },
                },
                EffectCard {
                    enabled: true,
                    effect: Effect::SoundMix {
                        mute_microphone: false,
                    },
                },
                EffectCard {
                    enabled: false,
                    effect: Effect::Limiter { ceiling_db: -1 },
                },
            ],
        }
    }
}

impl ApoConfig {
    pub fn denoising_enabled(&self) -> bool {
        self.enabled_effects()
            .any(|effect| matches!(effect, Effect::Denoise { .. }))
    }

    pub fn enabled_effects(&self) -> impl Iterator<Item = Effect> + '_ {
        self.effects
            .iter()
            .filter(|card| card.enabled)
            .map(|card| card.effect)
    }

    /// Runtime modules are matched by their position in the enabled chain.
    pub fn processing_change(&self, target: &Self) -> ProcessingChange {
        let mut old = self.enabled_effects();
        let mut new = target.enabled_effects();
        let mut change = ProcessingChange::Unchanged;
        loop {
            match (old.next(), new.next()) {
                (Some(old), Some(new)) if old == new => {}
                (Some(old), Some(new)) if old.can_update_in_place(new) => {
                    change = ProcessingChange::UpdateParameters;
                }
                (None, None) => return change,
                _ => return ProcessingChange::Rebuild,
            }
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.effects.len() <= MAX_EFFECT_CARDS, "too many DSP cards");
        let mut denoise_seen = false;
        let mut sound_mix_seen = false;
        for card in &self.effects {
            match card.effect {
                Effect::Denoise { .. } => {
                    anyhow::ensure!(!denoise_seen, "duplicate denoiser");
                    denoise_seen = true;
                }
                Effect::SoundMix { .. } => {
                    anyhow::ensure!(!sound_mix_seen, "duplicate sound mix");
                    sound_mix_seen = true;
                }
                Effect::Eq { settings } => {
                    anyhow::ensure!(
                        settings.bands.iter().all(|band| {
                            EqBand::FREQUENCY_RANGE.contains(&band.frequency_hz)
                                && EqBand::GAIN_RANGE.contains(&band.gain_tenths_db)
                                && EqBand::Q_RANGE.contains(&band.q_hundredths)
                        }),
                        "invalid EQ parameters"
                    );
                }
                Effect::Limiter { ceiling_db } => {
                    anyhow::ensure!((-30..=0).contains(&ceiling_db), "invalid limiter ceiling");
                }
                Effect::Gain { .. } => {}
            }
        }
        Ok(())
    }

    /// The saved configuration, or the defaults when none has been saved.
    pub fn load() -> anyhow::Result<Self> {
        let (key, value) = (
            HSTRING::from(APO_CONFIG_KEY),
            HSTRING::from(APO_CONFIG_VALUE),
        );
        let mut bytes = 0;
        let query = |data: Option<*mut _>, bytes: &mut u32| unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &key,
                &value,
                RRF_RT_REG_SZ,
                None,
                data,
                Some(bytes),
            )
        };
        let status = query(None, &mut bytes);
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(Self::default());
        }
        status.ok()?;
        let mut text = vec![0_u16; bytes as usize / 2];
        query(Some(text.as_mut_ptr().cast()), &mut bytes).ok()?;
        let text = String::from_utf16(&text[..bytes as usize / 2])?;
        let config: Self = serde_json::from_str(text.trim_end_matches('\0'))?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        self.validate()?;
        let text: Vec<u16> = serde_json::to_string(self)?
            .encode_utf16()
            .chain([0])
            .collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(APO_CONFIG_KEY),
                &HSTRING::from(APO_CONFIG_VALUE),
                REG_SZ.0,
                Some(text.as_ptr().cast()),
                size_of_val(text.as_slice()) as u32,
            )
        }
        .ok()?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectCard {
    pub enabled: bool,
    pub effect: Effect,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Effect {
    Gain { db: GainDb },
    Denoise { strength: NoiseReductionDb },
    Eq { settings: EqSettings },
    SoundMix { mute_microphone: bool },
    Limiter { ceiling_db: i8 },
}

impl Effect {
    fn can_update_in_place(self, target: Self) -> bool {
        matches!(
            (self, target),
            (Self::Gain { .. }, Self::Gain { .. })
                | (Self::Denoise { .. }, Self::Denoise { .. })
                | (Self::Eq { .. }, Self::Eq { .. })
                | (Self::SoundMix { .. }, Self::SoundMix { .. })
                | (Self::Limiter { .. }, Self::Limiter { .. })
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqBandKind {
    LowCut,
    LowShelf,
    Bell,
    HighShelf,
    HighCut,
}

impl EqBandKind {
    pub const ALL: [Self; 7] = [
        Self::LowCut,
        Self::LowShelf,
        Self::Bell,
        Self::Bell,
        Self::Bell,
        Self::HighShelf,
        Self::HighCut,
    ];

    pub fn is_cut(self) -> bool {
        matches!(self, Self::LowCut | Self::HighCut)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EqBand {
    pub enabled: bool,
    pub frequency_hz: u16,
    pub gain_tenths_db: i16,
    pub q_hundredths: u16,
}

impl EqBand {
    pub const FREQUENCY_RANGE: std::ops::RangeInclusive<u16> = 20..=20_000;
    pub const GAIN_RANGE: std::ops::RangeInclusive<i16> = -240..=240;
    pub const Q_RANGE: std::ops::RangeInclusive<u16> = 25..=1000;

    const fn new(frequency_hz: u16, q_hundredths: u16) -> Self {
        Self {
            enabled: false,
            frequency_hz,
            gain_tenths_db: 0,
            q_hundredths,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EqSettings {
    pub bands: [EqBand; EqBandKind::ALL.len()],
}

impl EqSettings {
    pub const FLAT: Self = Self {
        bands: [
            EqBand::new(80, 71),
            EqBand::new(150, 71),
            EqBand::new(320, 100),
            EqBand::new(1_200, 100),
            EqBand::new(3_200, 100),
            EqBand::new(8_000, 71),
            EqBand::new(16_000, 71),
        ],
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "u8", into = "u8")]
pub struct NoiseReductionDb(u8);

impl From<u8> for NoiseReductionDb {
    fn from(value: u8) -> Self {
        Self::new(value)
    }
}

impl From<NoiseReductionDb> for u8 {
    fn from(value: NoiseReductionDb) -> Self {
        value.0
    }
}

impl NoiseReductionDb {
    pub const MIN_VALUE: u8 = 1;
    pub const MAX_VALUE: u8 = 100;

    pub fn new(value: u8) -> Self {
        Self(value.clamp(Self::MIN_VALUE, Self::MAX_VALUE))
    }

    pub fn as_u8(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "i8", into = "i8")]
pub struct GainDb(i8);

impl From<i8> for GainDb {
    fn from(value: i8) -> Self {
        Self::new(value)
    }
}

impl From<GainDb> for i8 {
    fn from(gain: GainDb) -> Self {
        gain.0
    }
}

impl GainDb {
    pub const MIN_VALUE: i8 = -60;
    pub const MAX_VALUE: i8 = 60;

    pub fn new(value: i8) -> Self {
        Self(value.clamp(Self::MIN_VALUE, Self::MAX_VALUE))
    }

    pub fn is_mute(&self) -> bool {
        self.0 == Self::MIN_VALUE
    }

    pub fn as_i8(&self) -> i8 {
        self.0
    }

    pub fn as_f32_gain(&self) -> f32 {
        if self.is_mute() {
            0.0
        } else {
            10.0_f32.powf(self.0 as f32 / 20.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seven_band_settings_round_trip_and_update_in_place() {
        let mut original = ApoConfig::default();
        original.effects[1].enabled = true;
        let mut edited = original.clone();
        let Effect::Eq { settings } = &mut edited.effects[1].effect else {
            panic!("default EQ card");
        };
        settings.bands[0].enabled = true;
        settings.bands[3].gain_tenths_db = -25;
        assert_eq!(
            original.processing_change(&edited),
            ProcessingChange::UpdateParameters
        );
        edited.validate().unwrap();
        let text = serde_json::to_string(&edited).unwrap();
        let decoded: ApoConfig = serde_json::from_str(&text).unwrap();
        assert!(decoded == edited);
    }
}

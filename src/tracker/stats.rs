use serde::{Deserialize, Serialize};

use crate::config::SamplingMode;
use crate::protocol::types::{
    CarDamageSnapshot, CarStatusSnapshot, WheelValues, actual_tyre_compound_name,
    ers_deploy_mode_name, format_lap_time_ms, visual_tyre_compound_name,
};
use crate::tracker::downsample::TraceSample;

/// Standard F1 ERS battery capacity (4 MJ) used to report percentage alongside raw Joules.
pub const ERS_MAX_ENERGY_J: f32 = 4_000_000.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TyreLapSummary {
    pub actual_compound_id: u8,
    pub actual_compound: String,
    pub visual_compound_id: u8,
    pub visual_compound: String,
    pub age_laps: u8,
    pub wear_end_pct: WheelValues<f32>,
    pub wear_delta_pct: WheelValues<f32>,
    pub inner_temp_max_c: WheelValues<u8>,
    pub inner_temp_avg_c: WheelValues<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyLapSummary {
    pub fuel_in_tank_kg: f32,
    pub fuel_remaining_laps: f32,
    pub ers_store_energy_j: f32,
    pub ers_store_pct: f32,
    pub ers_deploy_mode_id: u8,
    pub ers_deploy_mode: String,
    #[serde(default)]
    pub race_position: u8,
    #[serde(default)]
    pub delta_to_car_in_front_s: f32,
    #[serde(default)]
    pub delta_to_leader_s: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LapSummaryRecord {
    pub lap_number: u8,
    pub valid: bool,
    pub lap_time_ms: u32,
    pub lap_time_str: String,
    pub sector1_ms: u32,
    pub sector2_ms: u32,
    pub sector3_ms: u32,
    pub sample_count: usize,
    pub sampling_mode: String,
    pub tyres: TyreLapSummary,
    pub strategy: StrategyLapSummary,
}

#[derive(Debug, Clone)]
pub struct CompletedLap {
    pub summary: LapSummaryRecord,
    pub trace: Vec<TraceSample>,
}

/// High-frequency accumulator for the lap currently in progress.
#[derive(Debug, Default)]
pub struct ActiveLapAccumulator {
    pub lap_number: Option<u8>,
    pub wear_start_pct: Option<[f32; 4]>,
    pub inner_temp_sum: [u64; 4],
    pub inner_temp_max: [u8; 4],
    pub inner_temp_count: u64,
    pub sector1_ms: u32,
    pub sector2_ms: u32,
    pub invalid_seen: bool,
}

impl ActiveLapAccumulator {
    pub fn start_lap(&mut self, lap_number: u8, current_wear: Option<[f32; 4]>) {
        self.lap_number = Some(lap_number);
        self.wear_start_pct = current_wear;
        self.inner_temp_sum = [0; 4];
        self.inner_temp_max = [0; 4];
        self.inner_temp_count = 0;
        self.sector1_ms = 0;
        self.sector2_ms = 0;
        self.invalid_seen = false;
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn observe_wear(&mut self, wear: [f32; 4]) {
        if self.wear_start_pct.is_none() {
            self.wear_start_pct = Some(wear);
        }
    }

    pub fn observe_inner_temps(&mut self, inner_temps: [u8; 4]) {
        for i in 0..4 {
            self.inner_temp_sum[i] += inner_temps[i] as u64;
            if inner_temps[i] > self.inner_temp_max[i] {
                self.inner_temp_max[i] = inner_temps[i];
            }
        }
        self.inner_temp_count += 1;
    }

    pub fn observe_lap_progress(&mut self, s1_ms: u32, s2_ms: u32, invalid: bool) {
        if s1_ms > 0 {
            self.sector1_ms = s1_ms;
        }
        if s2_ms > 0 {
            self.sector2_ms = s2_ms;
        }
        if invalid {
            self.invalid_seen = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finalize(
        &self,
        lap_number: u8,
        lap_time_ms: u32,
        race_position: u8,
        delta_to_car_in_front_ms: u32,
        delta_to_leader_ms: u32,
        damage: Option<CarDamageSnapshot>,
        status: Option<CarStatusSnapshot>,
        sampling_mode: SamplingMode,
        trace: Vec<TraceSample>,
    ) -> CompletedLap {
        let sector1_ms = self.sector1_ms;
        let sector2_ms = self.sector2_ms;
        let sector3_ms = if lap_time_ms > 0 && sector1_ms > 0 && sector2_ms > 0 {
            lap_time_ms.saturating_sub(sector1_ms.saturating_add(sector2_ms))
        } else {
            0
        };

        let wear_end = damage.map(|d| d.tyres_wear_pct).unwrap_or([0.0; 4]);
        let wear_start = self.wear_start_pct.unwrap_or(wear_end);
        let wear_delta = [
            round2((wear_end[0] - wear_start[0]).max(0.0)),
            round2((wear_end[1] - wear_start[1]).max(0.0)),
            round2((wear_end[2] - wear_start[2]).max(0.0)),
            round2((wear_end[3] - wear_start[3]).max(0.0)),
        ];
        let wear_end_rounded = [
            round2(wear_end[0]),
            round2(wear_end[1]),
            round2(wear_end[2]),
            round2(wear_end[3]),
        ];

        let avg_temps = if self.inner_temp_count > 0 {
            let denom = self.inner_temp_count as f32;
            [
                round1(self.inner_temp_sum[0] as f32 / denom),
                round1(self.inner_temp_sum[1] as f32 / denom),
                round1(self.inner_temp_sum[2] as f32 / denom),
                round1(self.inner_temp_sum[3] as f32 / denom),
            ]
        } else {
            [0.0; 4]
        };

        let st = status.unwrap_or(CarStatusSnapshot {
            front_brake_bias: 0,
            fuel_in_tank_kg: 0.0,
            fuel_remaining_laps: 0.0,
            actual_tyre_compound: 0,
            visual_tyre_compound: 0,
            tyres_age_laps: 0,
            ers_store_energy_j: 0.0,
            ers_deploy_mode: 0,
        });
        let ers_pct = round2((st.ers_store_energy_j / ERS_MAX_ENERGY_J * 100.0).clamp(0.0, 100.0));

        let summary = LapSummaryRecord {
            lap_number,
            valid: !self.invalid_seen,
            lap_time_ms,
            lap_time_str: format_lap_time_ms(lap_time_ms),
            sector1_ms,
            sector2_ms,
            sector3_ms,
            sample_count: trace.len(),
            sampling_mode: sampling_mode.as_str().to_string(),
            tyres: TyreLapSummary {
                actual_compound_id: st.actual_tyre_compound,
                actual_compound: actual_tyre_compound_name(st.actual_tyre_compound).to_string(),
                visual_compound_id: st.visual_tyre_compound,
                visual_compound: visual_tyre_compound_name(st.visual_tyre_compound).to_string(),
                age_laps: st.tyres_age_laps,
                wear_end_pct: WheelValues::from_udp_array(wear_end_rounded),
                wear_delta_pct: WheelValues::from_udp_array(wear_delta),
                inner_temp_max_c: WheelValues::from_udp_array(self.inner_temp_max),
                inner_temp_avg_c: WheelValues::from_udp_array(avg_temps),
            },
            strategy: StrategyLapSummary {
                fuel_in_tank_kg: round2(st.fuel_in_tank_kg),
                fuel_remaining_laps: round2(st.fuel_remaining_laps),
                ers_store_energy_j: round1(st.ers_store_energy_j),
                ers_store_pct: ers_pct,
                ers_deploy_mode_id: st.ers_deploy_mode,
                ers_deploy_mode: ers_deploy_mode_name(st.ers_deploy_mode).to_string(),
                race_position,
                delta_to_car_in_front_s: round3(delta_to_car_in_front_ms as f32 / 1000.0),
                delta_to_leader_s: round3(delta_to_leader_ms as f32 / 1000.0),
            },
        };

        CompletedLap { summary, trace }
    }
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f32) -> f32 {
    (v * 1000.0).round() / 1000.0
}

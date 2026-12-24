use crate::config::SamplingMode;

/// One aligned telemetry sample row exported to `hotlap.csv`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TraceSample {
    pub session_time_s: f32,
    pub lap_distance_m: f32,
    pub current_lap_time_ms: u32,
    pub sector1_ms: u32,
    pub sector2_ms: u32,
    pub lap_invalid: bool,
    pub speed_kph: u16,
    pub throttle: f32,
    pub brake: f32,
    pub steer: f32,
    pub gear: i8,
    pub drs: u8,
    pub g_lat: f32,
    pub g_lon: f32,
    pub tyre_surf_c: [u8; 4],
    pub tyre_inner_c: [u8; 4],
    pub brake_temp_c: [u16; 4],
    pub slip_ratio: [f32; 4],
    pub slip_angle: [f32; 4],
    pub susp_pos: [f32; 4],
    pub front_aero_height: f32,
    pub rear_aero_height: f32,
    pub tyre_psi: [f32; 4],
}

pub const HOTLAP_CSV_HEADER: &str = concat!(
    "lap_distance_m,current_lap_time_ms,sector1_ms,sector2_ms,lap_invalid,",
    "speed_kph,throttle,brake,steer,gear,drs,",
    "g_lat,g_lon,",
    "tyre_surf_rl,tyre_surf_rr,tyre_surf_fl,tyre_surf_fr,",
    "tyre_inner_rl,tyre_inner_rr,tyre_inner_fl,tyre_inner_fr,",
    "brake_temp_rl,brake_temp_rr,brake_temp_fl,brake_temp_fr,",
    "slip_ratio_rl,slip_ratio_rr,slip_ratio_fl,slip_ratio_fr,",
    "slip_angle_rl,slip_angle_rr,slip_angle_fl,slip_angle_fr,",
    "susp_pos_rl,susp_pos_rr,susp_pos_fl,susp_pos_fr,",
    "front_aero_height,rear_aero_height,",
    "tyre_psi_rl,tyre_psi_rr,tyre_psi_fl,tyre_psi_fr"
);

#[inline]
fn clean_f32(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

impl TraceSample {
    pub fn to_csv_row(&self) -> String {
        format!(
            "{:.1},{},{},{},{},{},{:.3},{:.3},{:.3},{},{},{:.3},{:.3},{},{},{},{},{},{},{},{},{},{},{},{},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.2},{:.2},{:.2},{:.2}",
            self.lap_distance_m,
            self.current_lap_time_ms,
            self.sector1_ms,
            self.sector2_ms,
            if self.lap_invalid { 1 } else { 0 },
            self.speed_kph,
            self.throttle,
            self.brake,
            self.steer,
            self.gear,
            self.drs,
            self.g_lat,
            self.g_lon,
            self.tyre_surf_c[0],
            self.tyre_surf_c[1],
            self.tyre_surf_c[2],
            self.tyre_surf_c[3],
            self.tyre_inner_c[0],
            self.tyre_inner_c[1],
            self.tyre_inner_c[2],
            self.tyre_inner_c[3],
            self.brake_temp_c[0],
            self.brake_temp_c[1],
            self.brake_temp_c[2],
            self.brake_temp_c[3],
            self.slip_ratio[0],
            self.slip_ratio[1],
            self.slip_ratio[2],
            self.slip_ratio[3],
            self.slip_angle[0],
            self.slip_angle[1],
            self.slip_angle[2],
            self.slip_angle[3],
            self.susp_pos[0],
            self.susp_pos[1],
            self.susp_pos[2],
            self.susp_pos[3],
            self.front_aero_height,
            self.rear_aero_height,
            clean_f32(self.tyre_psi[0]),
            clean_f32(self.tyre_psi[1]),
            clean_f32(self.tyre_psi[2]),
            clean_f32(self.tyre_psi[3]),
        )
    }
}

pub fn render_trace_csv(samples: &[TraceSample]) -> String {
    let mut out = String::with_capacity(HOTLAP_CSV_HEADER.len() + 2 + samples.len() * 220);
    out.push_str(HOTLAP_CSV_HEADER);
    out.push('\n');
    for sample in samples {
        out.push_str(&sample.to_csv_row());
        out.push('\n');
    }
    out
}

/// Downsampler that keeps a clean, monotonic per-lap trace with flashback rollback support.
#[derive(Debug, Default)]
pub struct LapTraceBuffer {
    samples: Vec<TraceSample>,
    last_time_s: Option<f32>,
    last_distance_m: Option<f32>,
}

impl LapTraceBuffer {
    pub fn reset(&mut self) {
        self.samples.clear();
        self.last_time_s = None;
        self.last_distance_m = None;
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn samples(&self) -> &[TraceSample] {
        &self.samples
    }

    pub fn take_samples(&mut self) -> Vec<TraceSample> {
        self.last_time_s = None;
        self.last_distance_m = None;
        std::mem::take(&mut self.samples)
    }

    /// Handle F1 25 Flashback / rewind when lap distance jumps backwards significantly on the same lap.
    pub fn rollback_to_distance(&mut self, new_distance_m: f32) {
        self.samples
            .retain(|s| s.lap_distance_m <= new_distance_m + 0.5);
        if let Some(last) = self.samples.last() {
            self.last_time_s = Some(last.session_time_s);
            self.last_distance_m = Some(last.lap_distance_m);
        } else {
            self.last_time_s = None;
            self.last_distance_m = None;
        }
    }

    /// Push a fused frame sample if it satisfies the active `SamplingMode`.
    /// Returns `true` if the sample was accepted.
    pub fn consider(&mut self, sample: TraceSample, mode: SamplingMode) -> bool {
        if !sample.lap_distance_m.is_finite() || sample.lap_distance_m < 0.0 {
            return false;
        }

        // Guard against duplicate or slight jitter backwards without a full flashback.
        if let Some(prev_dist) = self.last_distance_m {
            if sample.lap_distance_m + 20.0 < prev_dist {
                self.rollback_to_distance(sample.lap_distance_m);
            } else if sample.lap_distance_m < prev_dist - 0.1 {
                return false;
            }
        }

        let accept = match (self.last_time_s, self.last_distance_m) {
            (None, _) | (_, None) => true,
            (Some(prev_t), Some(prev_d)) => match mode {
                SamplingMode::Hz5 => (sample.session_time_s - prev_t) >= 0.200 - 1e-4,
                SamplingMode::Hz10 => (sample.session_time_s - prev_t) >= 0.100 - 1e-4,
                SamplingMode::Distance12m => (sample.lap_distance_m - prev_d) >= 12.0,
                SamplingMode::Distance15m => (sample.lap_distance_m - prev_d) >= 15.0,
            },
        };

        if accept {
            self.last_time_s = Some(sample.session_time_s);
            self.last_distance_m = Some(sample.lap_distance_m);
            self.samples.push(sample);
        }
        accept
    }
}

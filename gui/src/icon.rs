use lancelot_client::engine::Phase;

pub const SIZE: u32 = 32;

pub fn color(phase: Phase) -> [u8; 3] {
    match phase {
        Phase::Off => [140, 140, 140],
        Phase::Connecting => [230, 160, 30],
        Phase::Connected => [50, 180, 90],
    }
}

/// Ring with a center dot; color indicates the VPN state.
pub fn rgba(phase: Phase) -> Vec<u8> {
    let [r, g, b] = color(phase);
    let center = (SIZE as f32 - 1.0) / 2.0;
    let mut out = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let d = (x as f32 - center).hypot(y as f32 - center);
            let ring = 2.5 - (d - 12.5).abs();
            let dot = 6.0 - d;
            let alpha = ring.max(dot).clamp(0.0, 1.0);
            out.extend_from_slice(&[r, g, b, (alpha * 255.0) as u8]);
        }
    }
    out
}

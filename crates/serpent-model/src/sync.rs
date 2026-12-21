//! 动画时间轴与同步音频的映射规则（纯函数，便于单测）。
//!
//! yw-look 0.5.0 起可以把音频拖到时间轴，播放动画时音频同步播放。
//! 约定：动画时间 `t` 对应音频位置 `t + offset`；音频比动画短时停在末尾，
//! 拖动/循环回绕造成较大漂移时才重新 seek。

/// 动画当前时间（秒）→ 音频目标位置（秒）。
///
/// `offset` 是音频相对动画起点的偏移：负数表示音频比动画早开始（允许放在
/// frame 0 之前，见 yw-look「audio placement before frame zero」）。
pub fn audio_target(clip_time: f32, offset: f64) -> f64 {
    (clip_time as f64 + offset).max(0.0)
}

/// 是否需要重新 seek 音频。
///
/// `playing=true` 时阈值宽松（两边各走各的时钟，只在漂移 > 1/6 秒时纠正）；
/// `playing=false` 时阈值收紧（暂停状态下拖进度必须立即对齐）。
pub fn needs_seek(current: f64, target: f64, playing: bool, duration: f64) -> bool {
    if duration > 0.0 && target >= duration {
        // 音频已到末尾：只有当前位置还没停到末尾时才需要 seek。
        return current < duration - 1e-3;
    }
    let threshold = if playing { 1.0 / 6.0 } else { 1.0 / 12.0 };
    (current - target).abs() > threshold
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_target_applies_offset_and_clamps() {
        assert_eq!(audio_target(2.0, 0.0), 2.0);
        assert_eq!(audio_target(2.0, 3.5), 5.5);
        assert_eq!(audio_target(1.0, -3.0), 0.0, "音频放在 frame0 前时钳到 0");
    }

    #[test]
    fn playing_tolerates_small_drift_but_corrects_large() {
        assert!(!needs_seek(2.01, 2.0, true, 10.0));
        assert!(needs_seek(2.30, 2.0, true, 10.0));
    }

    #[test]
    fn paused_seeks_even_on_small_drag() {
        // 暂停时阈值 1/12≈0.083：0.1 秒的拖动要对齐，0.01 的抖动忽略。
        assert!(needs_seek(2.10, 2.0, false, 10.0));
        assert!(!needs_seek(2.01, 2.0, false, 10.0));
    }

    #[test]
    fn audio_shorter_than_animation_stops_at_end() {
        // 音频 4 秒、动画跑到 6 秒：目标越界，需要把音频停到末尾。
        assert!(needs_seek(3.9, 6.0, true, 4.0));
        assert!(!needs_seek(4.0, 6.0, true, 4.0));
    }
}

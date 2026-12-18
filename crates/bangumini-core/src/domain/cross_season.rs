//! 跨季连续追番集数偏移计算（对应 `shared/cross-season.ts`）。

use std::collections::HashMap;

use crate::models::Episode;

/// Bangumi 的 `ep` 是当前条目内编号，`sort` 是同类剧集的连续编号。
/// 两者的差值即当前季度在整部系列中的集数偏移。
pub fn get_cross_season_episode_offset(episodes: &[Episode]) -> u32 {
    let first_main = episodes
        .iter()
        .filter(|ep| ep.ep_type == 0 && ep.ep.is_finite() && ep.sort.is_finite())
        .min_by(|left, right| left.ep.total_cmp(&right.ep));

    let Some(first) = first_main else {
        return 0;
    };
    let diff = first.sort - first.ep;
    if diff <= 0.0 {
        0
    } else {
        diff.round() as u32
    }
}

/// 批量计算每个条目的跨季偏移；偏移为 0（含无分集数据）的条目不进入结果，
/// 调用方用 `unwrap_or(0)` 兜底即可退回单季计数。
pub fn build_cross_season_offsets(
    episodes_by_subject: &HashMap<u64, Vec<Episode>>,
) -> HashMap<u64, u32> {
    let mut offsets = HashMap::new();
    for (&subject_id, episodes) in episodes_by_subject {
        let offset = get_cross_season_episode_offset(episodes);
        if offset > 0 {
            offsets.insert(subject_id, offset);
        }
    }
    offsets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(ep_type: u32, ep: f64, sort: f64) -> Episode {
        Episode {
            id: sort as u64,
            ep_type,
            ep,
            sort,
            ..Default::default()
        }
    }

    #[test]
    fn computes_cross_season_offset_for_season_2_and_ignores_specials() {
        let season2 = vec![
            ep(1, 1.0, 1.0), // SP episode should be ignored
            ep(0, 2.0, 14.0),
            ep(0, 1.0, 13.0),
        ];
        assert_eq!(get_cross_season_episode_offset(&season2), 12);

        let season1 = vec![ep(0, 1.0, 1.0), ep(0, 2.0, 2.0)];
        assert_eq!(get_cross_season_episode_offset(&season1), 0);

        let map = build_cross_season_offsets(&HashMap::from([
            (100, season2),
            (101, season1),
            (102, vec![]),
        ]));
        assert_eq!(map.get(&100), Some(&12));
        assert!(!map.contains_key(&101));
        assert!(!map.contains_key(&102));
    }
}

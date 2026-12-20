// Also passed by value to the capture bridge. Zero denotes an ordered-out surface.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FilterCacheState {
    pub generation: u64,
    pub display: u32,
    pub ids: [u32; 3],
}
impl FilterCacheState {
    pub fn covers(self, next: Self) -> bool {
        if self.display != next.display {
            return false;
        }
        let (old_ids, old_count) = active_ids(self.ids);
        let (new_ids, new_count) = active_ids(next.ids);
        if self.generation == next.generation {
            return old_ids == new_ids;
        }
        self.generation < next.generation
            && old_count > new_count
            && new_ids[..new_count].iter().all(|id| old_ids.contains(id))
    }
}

pub fn active_ids(mut ids: [u32; 3]) -> ([u32; 3], usize) {
    ids.sort_unstable();
    let hidden = ids.partition_point(|&id| id == 0);
    ids.rotate_left(hidden);
    (ids, ids.len() - hidden)
}

// A visible window can have no interactive region (TrayOnly).
pub fn valid_hud(ids: [u32; 3], pill_surface: bool, panel: bool) -> bool {
    ids[0] != 0 && pill_surface == (ids[1] != 0) && panel == (ids[2] != 0)
}

pub fn on_overlay(ids: [u32; 3], target: i64, inside: bool) -> bool {
    if target == 0 {
        inside
    } else {
        target == i64::from(ids[1]) || target == i64::from(ids[2])
    }
}

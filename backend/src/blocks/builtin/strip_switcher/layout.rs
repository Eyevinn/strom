//! The strip's geometry: where each visible input's tile sits on the strip's
//! canvas. Pure: the builder places the compositor pads from it, and the
//! strip-layout API gives the same rectangles to clients.

/// Most tiles in one row.
pub const MAX_COLUMNS: usize = 5;
/// Most rows.
pub const MAX_ROWS: usize = 2;
/// Smallest tile edge, and tile edges are even (encoders need even sizes).
pub const MIN_TILE_EDGE: u32 = 16;
/// Largest tile edge.
pub const MAX_TILE_EDGE: u32 = 960;

/// What the strip is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripParams {
    /// Inputs in the strip: inputs `0..strip_inputs`.
    pub strip_inputs: usize,
    /// Tiles per row.
    pub columns: usize,
    pub tile_width: u32,
    pub tile_height: u32,
}

pub use strom_types::api::{StripLayout, StripTile as Tile};

/// The tiles in 1 or 2 rows, filled left to right, top to bottom. The canvas
/// is as wide as the widest row: `columns` tiles when there is a second row,
/// else as many as there are.
pub fn compute(p: &StripParams) -> Result<StripLayout, String> {
    if p.strip_inputs == 0 {
        return Err("the strip has no inputs".to_string());
    }
    if !(1..=MAX_COLUMNS).contains(&p.columns) {
        return Err(format!(
            "columns: {} is outside 1 .. {}",
            p.columns, MAX_COLUMNS
        ));
    }
    for (name, v) in [("tile_width", p.tile_width), ("tile_height", p.tile_height)] {
        if !(MIN_TILE_EDGE..=MAX_TILE_EDGE).contains(&v) || v % 2 != 0 {
            return Err(format!(
                "{}: {} must be even and in {} .. {}",
                name, v, MIN_TILE_EDGE, MAX_TILE_EDGE
            ));
        }
    }
    let rows = p.strip_inputs.div_ceil(p.columns);
    if rows > MAX_ROWS {
        return Err(format!(
            "{} inputs in {} columns need {} rows; at most {} rows are laid out",
            p.strip_inputs, p.columns, rows, MAX_ROWS
        ));
    }
    let columns_used = p.columns.min(p.strip_inputs);
    let tiles = (0..p.strip_inputs)
        .map(|i| Tile {
            input: i,
            x: (i % p.columns) as u32 * p.tile_width,
            y: (i / p.columns) as u32 * p.tile_height,
            width: p.tile_width,
            height: p.tile_height,
        })
        .collect();
    Ok(StripLayout {
        width: columns_used as u32 * p.tile_width,
        height: rows as u32 * p.tile_height,
        columns: columns_used,
        rows,
        tiles,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(n: usize, columns: usize) -> StripParams {
        StripParams {
            strip_inputs: n,
            columns,
            tile_width: 320,
            tile_height: 180,
        }
    }

    #[test]
    fn one_row_is_as_wide_as_its_tiles() {
        let l = compute(&params(3, 4)).unwrap();
        assert_eq!((l.width, l.height, l.rows, l.columns), (960, 180, 1, 3));
        assert_eq!(
            l.tiles[2],
            Tile {
                input: 2,
                x: 640,
                y: 0,
                width: 320,
                height: 180
            }
        );
    }

    #[test]
    fn four_in_four_columns_is_one_row() {
        let l = compute(&params(4, 4)).unwrap();
        assert_eq!((l.width, l.height), (1280, 180));
    }

    #[test]
    fn a_second_row_keeps_the_canvas_at_full_width() {
        let l = compute(&params(5, 4)).unwrap();
        assert_eq!((l.width, l.height, l.rows, l.columns), (1280, 360, 2, 4));
        assert_eq!(
            l.tiles[4],
            Tile {
                input: 4,
                x: 0,
                y: 180,
                width: 320,
                height: 180
            }
        );
        let l = compute(&params(8, 4)).unwrap();
        assert_eq!(
            l.tiles[7],
            Tile {
                input: 7,
                x: 960,
                y: 180,
                width: 320,
                height: 180
            }
        );
    }

    #[test]
    fn more_than_two_rows_is_refused() {
        assert!(compute(&params(9, 4)).unwrap_err().contains("rows"));
        assert!(compute(&params(10, 5)).is_ok());
        assert!(compute(&params(11, 5)).is_err());
    }

    #[test]
    fn bad_columns_and_tiles_are_refused() {
        assert!(compute(&params(2, 0)).is_err());
        assert!(compute(&params(2, 6)).is_err());
        assert!(compute(&params(0, 4)).is_err());
        let mut p = params(2, 4);
        p.tile_width = 321;
        assert!(compute(&p).unwrap_err().contains("even"));
        p.tile_width = 8;
        assert!(compute(&p).is_err());
    }
}

//! Set-of-Marks overlay data. Pure data (marked captures are not implemented,
//! so nothing is drawn here), ported for real so the type shape matches
//! `ghost_core::capture::Mark`.

#[derive(Debug, Clone, Copy)]
pub struct Mark {
    pub label: u32,
    pub x: i32,
    pub y: i32,
}

//! Find in the screen and scrollback, through Ghostty's search. The current match is also the
//! terminal's selection, so it is drawn and copied like one.

use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FindState {
    /// The current match, counted from the newest; `None` when there is none.
    pub index: Option<usize>,
    pub total: usize,
    /// False while older scrollback is still being searched.
    pub done: bool,
}

/// Part of a match on one viewport row: columns `from..=to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub row: usize,
    pub from: usize,
    pub to: usize,
}

impl Terminal {
    /// Starts a search for `text` (ASCII letters match either case); [`Self::find_refresh`]
    /// does the work and goes to the newest match. Empty text finds nothing.
    pub fn find(&mut self, text: &str) {
        self.clear_selection();
        if self.search.is_null() {
            check(unsafe { ghostty_search_new(ptr::null(), &mut self.search, self.term) }, "search");
        }
        let needle = GhosttyString { ptr: text.as_ptr(), len: text.len() };
        check(unsafe { ghostty_search_set(self.search, GHOSTTY_SEARCH_OPT_NEEDLE, &needle as *const _ as *const c_void) }, "search text");
        self.find_first = true;
    }

    /// Ends the search. The current match stays selected, to copy.
    pub fn find_end(&mut self) {
        unsafe { ghostty_search_free(self.search) };
        self.search = ptr::null_mut();
    }

    /// Goes to the next match, older or newer, wrapping around and scrolling to it.
    pub fn find_step(&mut self, older: bool) {
        if self.search.is_null() {
            return;
        }
        let step = if older { GHOSTTY_SEARCH_OPT_SELECT_NEXT } else { GHOSTTY_SEARCH_OPT_SELECT_PREV };
        if unsafe { ghostty_search_set(self.search, step, ptr::null()) } != GHOSTTY_SUCCESS {
            return;
        }
        self.find_first = false;
        let mut m: GhosttySelection = unsafe { zeroed() };
        m.size = size_of::<GhosttySelection>();
        if self.search_get(GHOSTTY_SEARCH_DATA_SELECTED_MATCH, &mut m) {
            check(unsafe { ghostty_terminal_set(self.term, GHOSTTY_TERMINAL_OPT_SELECTION, &m as *const _ as *const c_void) }, "select match");
        }
    }

    /// Catches up with new text, output and scrolling, in small steps for as long as `more`
    /// says there is time: a very large scrollback takes seconds. Newest matches come first.
    pub fn find_refresh(&mut self, mut more: impl FnMut() -> bool) -> FindState {
        if self.search.is_null() {
            return FindState { done: true, ..Default::default() };
        }
        let mut status: GhosttySearchStatus = GHOSTTY_SEARCH_STATUS_FEED_REQUIRED;
        let done = loop {
            if status == GHOSTTY_SEARCH_STATUS_FEED_REQUIRED {
                check(unsafe { ghostty_search_feed(self.search) }, "search feed");
            }
            check(unsafe { ghostty_search_tick(self.search, &mut status) }, "search tick");
            if status == GHOSTTY_SEARCH_STATUS_COMPLETE {
                break true;
            }
            if !more() {
                break false;
            }
        };
        let (mut total, mut index) = (0usize, 0usize);
        self.search_get(GHOSTTY_SEARCH_DATA_TOTAL_MATCHES, &mut total);
        if self.find_first && total > 0 {
            self.find_step(true);
            // Going there scrolled: list the matches in the new view.
            check(unsafe { ghostty_search_feed(self.search) }, "search feed");
        }
        let selected = self.search_get(GHOSTTY_SEARCH_DATA_SELECTED_INDEX, &mut index);
        FindState { index: selected.then_some(index), total, done }
    }

    /// Matches in the viewport, as of the last refresh, for highlighting.
    pub fn find_spans(&self, cols: usize, rows: usize) -> Vec<Span> {
        if self.search.is_null() {
            return vec![];
        }
        let mut buf: GhosttySelectionBuffer = unsafe { zeroed() };
        unsafe { ghostty_search_get(self.search, GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES, &mut buf as *mut _ as *mut c_void) };
        let mut matches: Vec<GhosttySelection> = Vec::with_capacity(buf.len);
        buf.ptr = matches.as_mut_ptr();
        buf.cap = matches.capacity();
        if buf.cap == 0 || !self.search_get(GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES, &mut buf) {
            return vec![];
        }
        // SAFETY: the call succeeded, so it wrote `len` items within the capacity it was given.
        unsafe { matches.set_len(buf.len) };
        let point = |r: &GhosttyGridRef| {
            let mut p: GhosttyPointCoordinate = unsafe { zeroed() };
            (unsafe { ghostty_terminal_point_from_grid_ref(self.term, r, GHOSTTY_POINT_TAG_VIEWPORT, &mut p) } == GHOSTTY_SUCCESS).then_some((p.x as usize, p.y as usize))
        };
        let mut out = vec![];
        for m in &matches {
            let (Some((x0, y0)), Some((x1, y1))) = (point(&m.start), point(&m.end)) else { continue };
            for row in y0..=y1.min(rows.saturating_sub(1)) {
                let from = if row == y0 { x0 } else { 0 };
                let to = if row == y1 { x1 } else { cols - 1 };
                out.push(Span { row, from, to: to.min(cols - 1) });
            }
        }
        out
    }

    fn search_get<T>(&self, key: GhosttySearchData, out: &mut T) -> bool {
        unsafe { ghostty_search_get(self.search, key, out as *mut _ as *mut c_void) == GHOSTTY_SUCCESS }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(lines: usize, scrollback: usize) -> Terminal {
        let mut t = Terminal::new(40, 10, scrollback);
        for i in 0..lines {
            t.write(format!("line {i} {}\r\n", if i % 100 == 0 { "Needle" } else { "hay" }).as_bytes());
        }
        t
    }

    fn screen(t: &mut Terminal) -> String {
        let mut f = Frame::default();
        t.update_frame(&mut f);
        f.rows.iter().map(|r| r.cells.iter().map(|c| if c.text.is_empty() { " " } else { &c.text }).collect::<String>() + "\n").collect()
    }

    fn found(t: &mut Terminal, text: &str) -> (Option<usize>, usize) {
        t.find(text);
        state(t)
    }

    fn state(t: &mut Terminal) -> (Option<usize>, usize) {
        let s = t.find_refresh(|| true);
        assert!(s.done);
        (s.index, s.total)
    }

    #[test]
    fn finds_in_scrollback_and_scrolls_there() {
        let mut t = numbered(1000, 5000);
        assert_eq!(found(&mut t, "needle"), (Some(0), 10));
        assert_eq!(t.selection_text().as_deref(), Some("Needle"));
        assert!(screen(&mut t).contains("line 900 "));
        t.find_step(true);
        assert_eq!(state(&mut t).0, Some(1));
        assert!(screen(&mut t).contains("line 800 "));
        t.find_step(false);
        assert_eq!(state(&mut t).0, Some(0));
        // Past the newest match it wraps to the oldest.
        t.find_step(false);
        assert_eq!(state(&mut t).0, Some(9));
        assert!(screen(&mut t).contains("line 0 "));
    }

    #[test]
    fn works_in_steps_newest_first() {
        let mut t = numbered(20_000, 20_000);
        t.find("needle");
        let mut s = t.find_refresh(|| false);
        assert!(!s.done);
        let mut calls = 1;
        while !s.done {
            s = t.find_refresh(|| false);
            calls += 1;
            assert!(calls < 10_000);
        }
        assert_eq!((s.index, s.total), (Some(0), 200));
        assert!(screen(&mut t).contains("line 19900 "));
    }

    #[test]
    fn spans_cover_matches_on_screen_even_when_wrapped() {
        let mut t = Terminal::new(10, 4, 100);
        t.write(b"a cat, a CAT\r\n");
        assert_eq!(found(&mut t, "cat").1, 2);
        let mut spans = t.find_spans(10, 4);
        spans.sort_by_key(|s| (s.row, s.from));
        assert_eq!(spans, [Span { row: 0, from: 2, to: 4 }, Span { row: 0, from: 9, to: 9 }, Span { row: 1, from: 0, to: 1 }]);
    }

    #[test]
    fn no_match_new_output_resize_and_ending() {
        let mut t = numbered(50, 1000);
        assert_eq!(found(&mut t, "absent"), (None, 0));
        assert!(t.selection_text().is_none() && t.find_spans(40, 10).is_empty());
        t.write(b"absent no more\r\n");
        assert_eq!(state(&mut t), (Some(0), 1));
        t.resize(20, 5, 8, 16);
        assert_eq!(state(&mut t).1, 1);
        assert_eq!(found(&mut t, ""), (None, 0));
        found(&mut t, "absent");
        t.find_end();
        assert_eq!(t.selection_text().as_deref(), Some("absent"), "stays selected to copy");
        t.find_step(true);
        assert_eq!(state(&mut t), (None, 0));
    }
}

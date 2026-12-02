//! The month view: a grid of whole weeks covering the shown month under a weekday header.
//! Clicking an event opens it; double-clicking an empty day, or dragging across days, starts a
//! new event there.

use crate::theme::Palette;
use crate::week::{Item, Rect, describe, mix, readable_on, rounded, set, small, text};
use chrono::{Datelike, Duration, Months, NaiveDate, NaiveDateTime, NaiveTime};
use gtk4::{self as gtk, cairo, gdk, glib, prelude::*};
use std::cell::RefCell;
use std::rc::Rc;

const DAY_HEADER: f64 = 28.0;
const DAY_NUM_HEIGHT: f64 = 26.0;
const PILL_HEIGHT: f64 = 21.0;
const PILL_GAP: f64 = 2.0;

type OpenFn = Box<dyn Fn(Item)>;
type CreateFn = Box<dyn Fn(NaiveDateTime, NaiveDateTime, bool)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pressed {
    Pill(usize),
    Overflow(NaiveDate),
}

struct State {
    first: NaiveDate,
    month_year: (i32, u32),
    weeks: usize,
    items: Vec<Item>,
    week_pills: Vec<Vec<WeekPill>>,
    palette: Palette,
    pills: Vec<(Rect, usize)>,
    overflows: Vec<(Rect, NaiveDate)>,
    ghost: Option<(NaiveDate, NaiveDate)>,
    pressed: Option<Pressed>,
    on_open: Option<OpenFn>,
    on_create: Option<CreateFn>,
}

#[derive(Clone)]
pub struct MonthView {
    pub root: gtk::Box,
    header: gtk::DrawingArea,
    body: gtk::DrawingArea,
    popover: gtk::Popover,
    state: Rc<RefCell<State>>,
}

impl MonthView {
    pub fn new(palette: Palette) -> Self {
        let header = gtk::DrawingArea::builder().content_height(DAY_HEADER as i32).hexpand(true).build();
        let body = gtk::DrawingArea::builder()
            .hexpand(true)
            .vexpand(true)
            .has_tooltip(true)
            .build();
        let popover = gtk::Popover::builder()
            .autohide(true)
            .has_arrow(true)
            .position(gtk::PositionType::Bottom)
            .build();
        popover.set_parent(&body);
        let pop_cleanup = popover.clone();
        body.connect_destroy(move |_| {
            pop_cleanup.unparent();
        });

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&header);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&body);

        let today = chrono::Local::now().date_naive();
        let (first, weeks) = grid_bounds(today.year(), today.month(), false);
        let state = Rc::new(RefCell::new(State {
            first,
            month_year: (today.year(), today.month()),
            weeks,
            items: Vec::new(),
            week_pills: Vec::new(),
            palette,
            pills: Vec::new(),
            overflows: Vec::new(),
            ghost: None,
            pressed: None,
            on_open: None,
            on_create: None,
        }));
        let view = Self { root, header, body, popover, state };
        view.connect_drawing();
        view.connect_input();

        // Keep today's marker current across midnight.
        let body_weak = view.body.downgrade();
        glib::timeout_add_seconds_local(60, move || match body_weak.upgrade() {
            Some(body) => {
                body.queue_draw();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        view
    }

    pub fn connect_open(&self, open: impl Fn(Item) + 'static) {
        self.state.borrow_mut().on_open = Some(Box::new(open));
    }

    pub fn connect_create(&self, create: impl Fn(NaiveDateTime, NaiveDateTime, bool) + 'static) {
        self.state.borrow_mut().on_create = Some(Box::new(create));
    }

    pub fn set_palette(&self, palette: Palette) {
        self.state.borrow_mut().palette = palette;
        self.redraw();
    }

    /// Shows the month `month_year` laid out on `weeks` rows starting at `first`.
    pub fn show(&self, first: NaiveDate, month_year: (i32, u32), weeks: usize, items: Vec<Item>) {
        self.popover.popdown();
        {
            let weeks = weeks.max(1);
            let week_pills = (0..weeks)
                .map(|row| layout_week_row(&items, first + Duration::days((row * 7) as i64)))
                .collect();
            let mut state = self.state.borrow_mut();
            state.first = first;
            state.month_year = month_year;
            state.weeks = weeks;
            state.week_pills = week_pills;
            state.items = items;
            state.ghost = None;
            state.pressed = None;
        }
        self.redraw();
    }

    fn redraw(&self) {
        self.header.queue_draw();
        self.body.queue_draw();
    }

    fn connect_drawing(&self) {
        let state = Rc::clone(&self.state);
        self.header.set_draw_func(move |area, cr, width, height| {
            draw_header(&state.borrow(), area, cr, f64::from(width), f64::from(height));
        });
        let state = Rc::clone(&self.state);
        self.body.set_draw_func(move |area, cr, width, height| {
            draw_body(&mut state.borrow_mut(), area, cr, f64::from(width), f64::from(height));
        });
    }

    fn connect_input(&self) {
        let click = gtk::GestureClick::new();
        let state = Rc::clone(&self.state);
        click.connect_pressed(move |_, _, x, y| {
            let mut state = state.borrow_mut();
            state.pressed = hit_target(&state, x, y);
        });
        let state = Rc::clone(&self.state);
        let body = self.body.clone();
        let popover = self.popover.clone();
        click.connect_released(move |_, presses, x, y| {
            let hit = hit_target(&state.borrow(), x, y);
            let pressed = state.borrow_mut().pressed.take();
            match hit.filter(|h| Some(*h) == pressed) {
                Some(Pressed::Pill(index)) => {
                    let item = state.borrow().items[index].clone();
                    if let Some(open) = &state.borrow().on_open {
                        open(item);
                    }
                }
                Some(Pressed::Overflow(day)) => {
                    let anchor = state
                        .borrow()
                        .overflows
                        .iter()
                        .find(|(_, d)| *d == day)
                        .map(|(rect, _)| *rect);
                    if let Some(rect) = anchor {
                        show_overflow_popover(&popover, &state, day, rect);
                    }
                }
                None if hit.is_none() && presses == 2 => {
                    let (w, h) = (f64::from(body.width()), f64::from(body.height()));
                    let day = {
                        let state = state.borrow();
                        cell_at(state.first, state.weeks, w, h, x, y)
                    };
                    if let (Some(day), Some(create)) = (day, &state.borrow().on_create) {
                        let start = day.and_time(NaiveTime::MIN);
                        create(start, start, true);
                    }
                }
                _ => {}
            }
        });
        self.body.add_controller(click);

        let drag = gtk::GestureDrag::new();
        let state = Rc::clone(&self.state);
        let body = self.body.clone();
        drag.connect_drag_update(move |gesture, dx, dy| {
            let Some((sx, sy)) = gesture.start_point() else { return };
            let (w, h) = (f64::from(body.width()), f64::from(body.height()));
            let mut state = state.borrow_mut();
            if hit_target(&state, sx, sy).is_some() {
                return;
            }
            if state.ghost.is_none() && dx.hypot(dy) < 8.0 {
                return;
            }
            let Some(start_day) = cell_at(state.first, state.weeks, w, h, sx, sy) else { return };
            let end_day = cell_at(state.first, state.weeks, w, h, (sx + dx).clamp(0.0, w - 1.0), (sy + dy).clamp(0.0, h - 1.0))
                .unwrap_or(start_day);
            state.pressed = None;
            state.ghost = Some((start_day, end_day));
            drop(state);
            body.queue_draw();
        });
        let state = Rc::clone(&self.state);
        let body = self.body.clone();
        drag.connect_drag_end(move |_, _, _| {
            let ghost = state.borrow_mut().ghost.take();
            body.queue_draw();
            let Some((a, b)) = ghost else { return };
            let (first, last) = (a.min(b), a.max(b));
            if let Some(create) = &state.borrow().on_create {
                create(first.and_time(NaiveTime::MIN), last.and_time(NaiveTime::MIN), true);
            }
        });
        self.body.add_controller(drag);

        let state = Rc::clone(&self.state);
        self.body.connect_query_tooltip(move |_, x, y, _, tooltip| {
            let state = state.borrow();
            let Some((_, index)) = state.pills.iter().rev().find(|(rect, _)| rect.contains(f64::from(x), f64::from(y))) else {
                return false;
            };
            tooltip.set_text(Some(&describe(&state.items[*index].occurrence)));
            true
        });
    }
}

fn hit_target(state: &State, x: f64, y: f64) -> Option<Pressed> {
    if let Some((_, day)) = state.overflows.iter().rev().find(|(rect, _)| rect.contains(x, y)) {
        return Some(Pressed::Overflow(*day));
    }
    state
        .pills
        .iter()
        .rev()
        .find(|(rect, _)| rect.contains(x, y))
        .map(|(_, index)| Pressed::Pill(*index))
}

fn show_overflow_popover(popover: &gtk::Popover, state: &Rc<RefCell<State>>, day: NaiveDate, anchor: Rect) {
    let day_items: Vec<Item> = {
        let state = state.borrow();
        let mut indices: Vec<usize> = state
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item_day_span(item).is_some_and(|(s, e)| s <= day && day <= e))
            .map(|(i, _)| i)
            .collect();
        indices.sort_by_key(|&i| {
            let occ = &state.items[i].occurrence;
            (!occ.all_day, occ.start, std::cmp::Reverse(occ.end))
        });
        indices.into_iter().map(|i| state.items[i].clone()).collect()
    };

    let container = gtk::Box::new(gtk::Orientation::Vertical, 6);
    container.set_margin_start(8);
    container.set_margin_end(8);
    container.set_margin_top(6);
    container.set_margin_bottom(6);
    let heading = gtk::Label::builder()
        .label(day.format("%A, %-d %B").to_string())
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    container.append(&heading);

    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    for item in day_items {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let color = item.color;
        let dot = gtk::DrawingArea::builder()
            .content_width(10)
            .content_height(10)
            .valign(gtk::Align::Center)
            .build();
        dot.set_draw_func(move |_, cr, w, h| {
            cr.set_source_rgb(color.0, color.1, color.2);
            cr.arc(f64::from(w) / 2.0, f64::from(h) / 2.0, 4.5, 0.0, std::f64::consts::TAU);
            let _ = cr.fill();
        });
        let title = if item.occurrence.summary.is_empty() {
            "(No title)"
        } else {
            &item.occurrence.summary
        };
        let label_text = if item.occurrence.all_day {
            title.to_owned()
        } else {
            format!("{}  {title}", item.occurrence.start.format("%H:%M"))
        };
        let label = gtk::Label::builder()
            .label(label_text)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(34)
            .build();
        row.append(&dot);
        row.append(&label);

        let button = gtk::Button::builder().child(&row).css_classes(["flat"]).build();
        let state_ref = Rc::clone(state);
        let pop = popover.clone();
        button.connect_clicked(move |_| {
            pop.popdown();
            if let Some(open) = &state_ref.borrow().on_open {
                open(item.clone());
            }
        });
        list.append(&button);
    }

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .min_content_width(220)
        .max_content_height(300)
        .child(&list)
        .build();
    container.append(&scroll);

    popover.set_child(Some(&container));
    popover.set_pointing_to(Some(&gdk::Rectangle::new(
        anchor.x.round() as i32,
        anchor.y.round() as i32,
        anchor.w.round().max(1.0) as i32,
        anchor.h.round().max(1.0) as i32,
    )));
    popover.popup();
}

/// The first cell date and row count (4, 5, or 6 whole weeks) covering `year`/`month`.
pub fn grid_bounds(year: i32, month: u32, week_starts_sunday: bool) -> (NaiveDate, usize) {
    let first_of_month = NaiveDate::from_ymd_opt(year, month, 1).expect("a valid month start");
    let offset = if week_starts_sunday {
        first_of_month.weekday().num_days_from_sunday()
    } else {
        first_of_month.weekday().num_days_from_monday()
    };
    let grid_start = first_of_month - Duration::days(i64::from(offset));
    let next_month = first_of_month + Months::new(1);
    let last_of_month = next_month - Duration::days(1);
    let total_days = (last_of_month - grid_start).num_days() + 1;
    let weeks = ((total_days + 6) / 7).max(4) as usize;
    (grid_start, weeks)
}

/// Moves `date` forward or backward by `delta` calendar months, clamping to the target month's length.
pub fn shift_month(date: NaiveDate, delta: i32) -> NaiveDate {
    if delta >= 0 {
        date + Months::new(delta as u32)
    } else {
        date - Months::new(delta.unsigned_abs())
    }
}

/// The date under `(x, y)` in a 7-column by `weeks`-row grid.
pub(crate) fn cell_at(first: NaiveDate, weeks: usize, width: f64, height: f64, x: f64, y: f64) -> Option<NaiveDate> {
    if weeks == 0 || width <= 0.0 || height <= 0.0 || x < 0.0 || y < 0.0 || x >= width || y >= height {
        return None;
    }
    let col = ((x / (width / 7.0)).floor() as i64).clamp(0, 6);
    let row = ((y / (height / weeks as f64)).floor() as i64).clamp(0, weeks as i64 - 1);
    Some(first + Duration::days(row * 7 + col))
}

/// Inclusive local-date span `(start_day, end_day)` of `item`.
fn item_day_span(item: &Item) -> Option<(NaiveDate, NaiveDate)> {
    let start = item.occurrence.start.date_naive();
    let end = if item.occurrence.end <= item.occurrence.start {
        start
    } else {
        (item.occurrence.end - Duration::seconds(1)).date_naive().max(start)
    };
    Some((start, end))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WeekPill {
    index: usize,
    start_col: usize,
    end_col: usize,
    lane: usize,
    /// Rendered as a filled multi-day/all-day bar rather than a timed event pill.
    solid: bool,
    /// Whether the event begins before this week row.
    continues_left: bool,
    /// Whether the event continues past this week row.
    continues_right: bool,
}

/// Assigns non-overlapping horizontal lanes to all items touching the week starting at `week_first`.
fn layout_week_row(items: &[Item], week_first: NaiveDate) -> Vec<WeekPill> {
    let week_last = week_first + Duration::days(6);
    let mut entries: Vec<(usize, usize, usize, bool, bool, bool)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let (start_day, end_day) = item_day_span(item)?;
            if end_day < week_first || start_day > week_last {
                return None;
            }
            let solid = item.occurrence.all_day || end_day > start_day;
            let start_col = (start_day.max(week_first) - week_first).num_days() as usize;
            let end_col = (end_day.min(week_last) - week_first).num_days() as usize;
            Some((index, start_col, end_col, solid, start_day < week_first, end_day > week_last))
        })
        .collect();

    // Solid bars (all-day and multi-day) pack first, longest spans on top; then timed events by start.
    entries.sort_by_key(|&(index, start_col, end_col, solid, _, _)| {
        let occ = &items[index].occurrence;
        (!solid, start_col, std::cmp::Reverse(end_col), occ.start)
    });

    let mut lanes: Vec<[bool; 7]> = Vec::new();
    entries
        .into_iter()
        .map(|(index, start_col, end_col, solid, continues_left, continues_right)| {
            let lane = match lanes.iter().position(|used| (start_col..=end_col).all(|c| !used[c])) {
                Some(lane) => lane,
                None => {
                    lanes.push([false; 7]);
                    lanes.len() - 1
                }
            };
            lanes[lane][start_col..=end_col].fill(true);
            WeekPill { index, start_col, end_col, lane, solid, continues_left, continues_right }
        })
        .collect()
}

/// Splits a week's lane assignments into visible sub-spans and per-column hidden counts for `capacity` lanes.
fn clip_week_row(pills: &[WeekPill], capacity: usize) -> (Vec<WeekPill>, [usize; 7]) {
    let capacity = capacity.max(1);
    let mut overflows = [false; 7];
    for pill in pills {
        if pill.lane >= capacity {
            overflows[pill.start_col..=pill.end_col].fill(true);
        }
    }

    let limit = |c: usize| if overflows[c] { capacity.saturating_sub(1) } else { capacity };
    let mut visible = Vec::new();
    let mut hidden = [0usize; 7];

    for pill in pills {
        let mut run_start: Option<usize> = None;
        for (c, hidden_count) in hidden.iter_mut().enumerate().take(pill.end_col + 1).skip(pill.start_col) {
            if pill.lane < limit(c) {
                run_start.get_or_insert(c);
            } else {
                *hidden_count += 1;
                if let Some(start) = run_start.take() {
                    visible.push(WeekPill {
                        start_col: start,
                        end_col: c - 1,
                        continues_left: pill.continues_left || start > pill.start_col,
                        continues_right: true,
                        ..*pill
                    });
                }
            }
        }
        if let Some(start) = run_start {
            visible.push(WeekPill {
                start_col: start,
                end_col: pill.end_col,
                continues_left: pill.continues_left || start > pill.start_col,
                continues_right: pill.continues_right,
                ..*pill
            });
        }
    }
    (visible, hidden)
}

fn draw_header(state: &State, area: &gtk::DrawingArea, cr: &cairo::Context, width: f64, height: f64) {
    let palette = &state.palette;
    let col_w = (width / 7.0).max(1.0);
    set(cr, palette.background, 1.0);
    let _ = cr.paint();

    let today_weekday = chrono::Local::now().date_naive().weekday();
    let in_current_month = {
        let today = chrono::Local::now().date_naive();
        (today.year(), today.month()) == state.month_year
    };

    for col in 0..7 {
        let date = state.first + Duration::days(col);
        let x = col_w * col as f64;
        let is_today_col = in_current_month && date.weekday() == today_weekday;
        text(
            area,
            cr,
            &small(&date.format("%a").to_string().to_uppercase()),
            x + 10.0,
            6.0,
            col_w - 14.0,
            None,
            if is_today_col { palette.accent } else { palette.muted },
            1.0,
        );
        if col > 0 {
            set(cr, palette.foreground, 0.08);
            cr.rectangle(x.round() - 0.5, 6.0, 1.0, (height - 12.0).max(0.0));
            let _ = cr.fill();
        }
    }
}

fn draw_body(state: &mut State, area: &gtk::DrawingArea, cr: &cairo::Context, width: f64, height: f64) {
    let palette = state.palette.clone();
    let weeks = state.weeks.max(1);
    let col_w = (width / 7.0).max(1.0);
    let row_h = (height / weeks as f64).max(1.0);
    let today = chrono::Local::now().date_naive();
    let (shown_year, shown_month) = state.month_year;

    set(cr, palette.background, 1.0);
    let _ = cr.paint();

    // Cell backgrounds: out-of-month tint, today highlight, and drag ghost selection.
    let ghost_range = state.ghost.map(|(a, b)| (a.min(b), a.max(b)));
    for row in 0..weeks {
        let y = row_h * row as f64;
        for col in 0..7 {
            let day = state.first + Duration::days((row * 7 + col) as i64);
            let x = col_w * col as f64;
            let in_month = day.year() == shown_year && day.month() == shown_month;
            if !in_month {
                set(cr, palette.foreground, 0.025);
                cr.rectangle(x, y, col_w, row_h);
                let _ = cr.fill();
            }
            if day == today {
                set(cr, palette.accent, 0.05);
                cr.rectangle(x, y, col_w, row_h);
                let _ = cr.fill();
            }
            if let Some((lo, hi)) = ghost_range
                && day >= lo
                && day <= hi
            {
                let rect = Rect { x: x + 2.0, y: y + 2.0, w: (col_w - 4.0).max(1.0), h: (row_h - 4.0).max(1.0) };
                rounded(cr, rect, palette.small_radius());
                set(cr, palette.accent, 0.22);
                let _ = cr.fill_preserve();
                set(cr, palette.accent, 0.8);
                cr.set_line_width(1.0);
                let _ = cr.stroke();
            }
        }
    }

    // Grid lines matching WeekView hairlines.
    set(cr, palette.foreground, 0.09);
    cr.set_line_width(1.0);
    for col in 1..7 {
        let x = (col_w * col as f64).round() + 0.5;
        cr.move_to(x, 0.0);
        cr.line_to(x, height);
        let _ = cr.stroke();
    }
    for row in 1..weeks {
        let y = (row_h * row as f64).round() + 0.5;
        cr.move_to(0.0, y);
        cr.line_to(width, y);
        let _ = cr.stroke();
    }

    // Day numbers.
    for row in 0..weeks {
        let y = row_h * row as f64;
        for col in 0..7 {
            let day = state.first + Duration::days((row * 7 + col) as i64);
            let x = col_w * col as f64;
            let in_month = day.year() == shown_year && day.month() == shown_month;
            let is_today = day == today;
            let label = if day.day() == 1 && !is_today {
                day.format("%-d %b").to_string()
            } else {
                day.format("%-d").to_string()
            };
            if is_today {
                set(cr, palette.accent, 1.0);
                let marker = Rect { x: x + 6.0, y: y + 3.0, w: 24.0, h: 20.0 };
                rounded(cr, marker, if palette.radius > 0.0 { 10.0 } else { 0.0 });
                let _ = cr.fill();
                let layout = area.create_pango_layout(None);
                layout.set_markup(&format!("<span size='small' weight='bold'>{label}</span>"));
                let (_, logical) = layout.pixel_extents();
                set(cr, readable_on(palette.accent), 1.0);
                cr.move_to(
                    marker.x + marker.w / 2.0 - f64::from(logical.width()) / 2.0,
                    marker.y + marker.h / 2.0 - f64::from(logical.height()) / 2.0,
                );
                pangocairo::functions::show_layout(cr, &layout);
            } else {
                let markup = if day.day() == 1 {
                    format!("<span size='small' weight='bold'>{}</span>", glib::markup_escape_text(&label))
                } else {
                    small(&label)
                };
                text(
                    area,
                    cr,
                    &markup,
                    x + 8.0,
                    y + 5.0,
                    col_w - 12.0,
                    None,
                    if in_month { palette.foreground } else { palette.muted },
                    if in_month { 0.9 } else { 0.8 },
                );
            }
        }
    }

    // Events and "+N more" overflow chips per week row.
    state.pills.clear();
    state.overflows.clear();
    if row_h < DAY_NUM_HEIGHT + 12.0 {
        return;
    }
    let capacity = ((row_h - DAY_NUM_HEIGHT - 4.0) / PILL_HEIGHT).floor().max(1.0) as usize;

    for row in 0..weeks {
        let week_first = state.first + Duration::days((row * 7) as i64);
        let row_top = row_h * row as f64;
        let all_pills = state.week_pills.get(row).map(Vec::as_slice).unwrap_or(&[]);
        let (visible, hidden) = clip_week_row(all_pills, capacity);

        let _ = cr.save();
        cr.rectangle(0.0, row_top, width, row_h);
        cr.clip();

        for pill in visible {
            let item = &state.items[pill.index];
            let left_pad = if pill.continues_left { 0.0 } else { 3.0 };
            let right_pad = if pill.continues_right { 0.0 } else { 3.0 };
            let rect = Rect {
                x: col_w * pill.start_col as f64 + left_pad,
                y: row_top + DAY_NUM_HEIGHT + pill.lane as f64 * PILL_HEIGHT,
                w: (col_w * (pill.end_col - pill.start_col + 1) as f64 - left_pad - right_pad).max(4.0),
                h: PILL_HEIGHT - PILL_GAP,
            };
            let occurrence = &item.occurrence;
            let raw_title = if occurrence.summary.is_empty() { "(No title)" } else { &occurrence.summary };

            if pill.solid {
                rounded(cr, rect, palette.small_radius());
                set(cr, item.color, if item.read_only { 0.78 } else { 0.9 });
                let _ = cr.fill();
                let label = if occurrence.all_day || pill.continues_left {
                    raw_title.to_owned()
                } else {
                    format!("{} {raw_title}", occurrence.start.format("%H:%M"))
                };
                text(area, cr, &small(&label), rect.x + 6.0, rect.y + 2.0, rect.w - 10.0, None, readable_on(item.color), 1.0);
            } else {
                rounded(cr, rect, palette.small_radius());
                let fill = mix(palette.background, item.color, if palette.dark { 0.30 } else { 0.20 });
                set(cr, fill, 1.0);
                let _ = cr.fill();
                set(cr, item.color, 1.0);
                rounded(cr, Rect { w: 3.0, ..rect }, palette.small_radius().min(2.0));
                let _ = cr.fill();
                let time = occurrence.start.format("%H:%M");
                let title = glib::markup_escape_text(raw_title);
                let markup = format!("<span size='small'><span alpha='80%'>{time}</span> {title}</span>");
                text(
                    area,
                    cr,
                    &markup,
                    rect.x + 7.0,
                    rect.y + 2.0,
                    rect.w - 10.0,
                    None,
                    palette.foreground,
                    if item.read_only { 0.8 } else { 1.0 },
                );
            }
            state.pills.push((rect, pill.index));
        }

        let overflow_lane = capacity.saturating_sub(1);
        for (col, &count) in hidden.iter().enumerate() {
            if count == 0 {
                continue;
            }
            let day = week_first + Duration::days(col as i64);
            let rect = Rect {
                x: col_w * col as f64 + 3.0,
                y: row_top + DAY_NUM_HEIGHT + overflow_lane as f64 * PILL_HEIGHT,
                w: (col_w - 6.0).max(4.0),
                h: PILL_HEIGHT - PILL_GAP,
            };
            let markup = format!("<span size='small' weight='bold'>+{count} more</span>");
            text(area, cr, &markup, rect.x + 5.0, rect.y + 2.0, rect.w - 8.0, None, palette.muted, 1.0);
            state.overflows.push((rect, day));
        }

        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use signet_core::event::Occurrence;

    fn make_item(summary: &str, start: NaiveDateTime, end: NaiveDateTime, all_day: bool) -> Item {
        let local = signet_core::Tz::UTC;
        Item {
            occurrence: Occurrence {
                uid: summary.to_owned(),
                recurrence_id: None,
                summary: summary.to_owned(),
                location: String::new(),
                description: String::new(),
                conference: None,
                organizer: None,
                attendees: Vec::new(),
                all_day,
                start: signet_core::event::resolve(local, start),
                end: signet_core::event::resolve(local, end),
                recurring: false,
            },
            resource: 1,
            calendar: 1,
            color: (0.4, 0.6, 0.9),
            read_only: false,
        }
    }

    #[test]
    fn grid_bounds_cover_entire_month_for_monday_and_sunday_starts() {
        // December 2026 starts on Tuesday, ends on Thursday (31 days).
        let (start_mon, weeks_mon) = grid_bounds(2026, 12, false);
        assert_eq!(start_mon, NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
        assert_eq!(weeks_mon, 5);

        let (start_sun, weeks_sun) = grid_bounds(2026, 12, true);
        assert_eq!(start_sun, NaiveDate::from_ymd_opt(2026, 11, 29).unwrap());
        assert_eq!(weeks_sun, 5);

        // May 2026 starts on Friday, ends on Sunday (31 days) -> 6 rows when starting Sunday.
        let (may_sun, may_weeks_sun) = grid_bounds(2026, 5, true);
        assert_eq!(may_sun, NaiveDate::from_ymd_opt(2026, 4, 26).unwrap());
        assert_eq!(may_weeks_sun, 6);

        // February 2026 starts on Sunday (28 days) -> 4 exact rows when starting Sunday.
        let (feb_sun, feb_weeks_sun) = grid_bounds(2026, 2, true);
        assert_eq!(feb_sun, NaiveDate::from_ymd_opt(2026, 2, 1).unwrap());
        assert_eq!(feb_weeks_sun, 4);
    }

    #[test]
    fn shift_month_clamps_end_of_month() {
        let jan31 = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        assert_eq!(shift_month(jan31, 1), NaiveDate::from_ymd_opt(2026, 2, 28).unwrap());
        assert_eq!(shift_month(jan31, -1), NaiveDate::from_ymd_opt(2025, 12, 31).unwrap());
    }

    #[test]
    fn cell_at_maps_coordinates_to_dates() {
        let first = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        assert_eq!(cell_at(first, 5, 700.0, 500.0, 50.0, 50.0), Some(first));
        assert_eq!(cell_at(first, 5, 700.0, 500.0, 250.0, 150.0), Some(first + Duration::days(9)));
        assert_eq!(cell_at(first, 5, 700.0, 500.0, -1.0, 50.0), None);
        assert_eq!(cell_at(first, 5, 700.0, 500.0, 700.0, 50.0), None);
    }

    #[test]
    fn layout_and_clip_pack_spans_and_count_overflow() {
        let week_first = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let d = |offset| (week_first + Duration::days(offset)).and_hms_opt(0, 0, 0).unwrap();
        let t = |offset, h| (week_first + Duration::days(offset)).and_hms_opt(h, 0, 0).unwrap();

        let items = vec![
            make_item("Offsite", d(0), d(3), true),     // Mon..Wed (3 days)
            make_item("Standup", t(1, 9), t(1, 10), false),
            make_item("Lunch", t(1, 12), t(1, 13), false),
            make_item("Review", t(1, 15), t(1, 16), false),
        ];

        let pills = layout_week_row(&items, week_first);
        assert_eq!(pills.len(), 4);
        assert_eq!((pills[0].start_col, pills[0].end_col, pills[0].lane, pills[0].solid), (0, 2, 0, true));

        // With capacity 3, Tuesday (col 1) has 4 events -> 2 visible + 2 hidden ("+2 more").
        let (visible, hidden) = clip_week_row(&pills, 3);
        assert_eq!(hidden, [0, 2, 0, 0, 0, 0, 0]);
        assert!(visible.iter().any(|p| p.index == 0 && p.start_col == 0 && p.end_col == 2));
        assert_eq!(visible.iter().filter(|p| p.start_col <= 1 && p.end_col >= 1).count(), 2);
    }
}

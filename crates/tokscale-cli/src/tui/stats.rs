use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use chrono::NaiveDate;

use super::data::{calculate_streaks, DailySourceInfo, DailyUsage, TokenBreakdown, UsageData};
use super::i18n::MessageKey;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GraphMetric {
    #[default]
    Cost,
    Tokens,
    CacheHitRate,
}

impl GraphMetric {
    pub const ALL: [Self; 3] = [Self::Cost, Self::Tokens, Self::CacheHitRate];

    pub fn label(self) -> MessageKey {
        match self {
            Self::Cost => MessageKey::ColCost,
            Self::Tokens => MessageKey::ColTokens,
            Self::CacheHitRate => MessageKey::StatsCacheHitRate,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatsPicker {
    Metric,
    Harness,
    Model,
}

impl StatsPicker {
    pub fn label(self) -> MessageKey {
        match self {
            Self::Metric => MessageKey::StatsMetric,
            Self::Harness => MessageKey::StatsHarness,
            Self::Model => MessageKey::ColModel,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatsFilters {
    pub harnesses: BTreeSet<String>,
    pub models: BTreeSet<String>,
}

impl StatsFilters {
    fn is_active(&self) -> bool {
        !self.harnesses.is_empty() || !self.models.is_empty()
    }

    fn includes_harness(&self, harness: &str) -> bool {
        self.harnesses.is_empty() || self.harnesses.contains(harness)
    }

    fn includes_model(&self, model: &str) -> bool {
        self.models.is_empty() || self.models.contains(model)
    }
}

#[derive(Default)]
pub(crate) struct StatsSelection {
    pub metric: GraphMetric,
    pub filters: StatsFilters,
}

#[derive(Default)]
pub(crate) struct StatsState {
    pub selection: Rc<RefCell<StatsSelection>>,
    scope: Option<(StatsFilters, Rc<StatsScope>)>,
}

impl StatsState {
    pub fn invalidate(&mut self) {
        self.scope = None;
    }

    pub fn scope(&mut self, data: &UsageData) -> Rc<StatsScope> {
        let selection = self.selection.borrow();
        if let Some((filters, scope)) = &self.scope {
            if *filters == selection.filters {
                return Rc::clone(scope);
            }
        }

        let scope = Rc::new(StatsScope::new(data, &selection.filters));
        self.scope = Some((selection.filters.clone(), Rc::clone(&scope)));
        scope
    }

    pub fn harness_options(&self, data: &UsageData) -> BTreeSet<String> {
        data.stats_days()
            .iter()
            .flat_map(|day| day.source_breakdown.keys().cloned())
            .collect()
    }

    pub fn model_options(&self, data: &UsageData) -> Vec<String> {
        let selection = self.selection.borrow();
        let mut preferred = BTreeSet::new();
        let mut other = BTreeSet::new();
        for day in data.stats_days() {
            for (harness, source) in &day.source_breakdown {
                if selection.filters.includes_harness(harness) {
                    preferred.extend(source.models.keys().cloned());
                } else {
                    other.extend(source.models.keys().cloned());
                }
            }
        }
        preferred
            .iter()
            .cloned()
            .chain(other.difference(&preferred).cloned())
            .collect()
    }
}

pub(crate) struct StatsScope {
    daily: Option<Vec<DailyUsage>>,
    pub max_cost: f64,
    pub max_tokens: u64,
    pub cache_scale: Option<CacheRateScale>,
    pub streaks: (u32, u32),
    pub favorite_model: Option<String>,
    pub sessions: Option<usize>,
}

impl StatsScope {
    fn new(data: &UsageData, filters: &StatsFilters) -> Self {
        let all = data.stats_days();
        let daily = filters.is_active().then(|| filter_days(all, filters));
        let days = daily.as_deref().unwrap_or(all);
        let cache_scale = CacheRateScale::new(
            all.iter().filter_map(|day| day.tokens.cache_hit_rate()),
        )
        .or_else(|| {
            // A source with incomplete counts can invalidate every whole-day
            // rate while still leaving useful, filterable source/model rows.
            CacheRateScale::new(all.iter().flat_map(|day| {
                day.source_breakdown
                    .values()
                    .flat_map(|source| source.models.values())
                    .filter_map(|model| model.tokens.cache_hit_rate())
            }))
        });
        let streaks = if filters.is_active() {
            calculate_streaks(days)
        } else {
            (data.current_streak, data.longest_streak)
        };

        let (favorite_model, sessions) = if filters.is_active() {
            let mut model_costs = BTreeMap::<&str, f64>::new();
            for day in days {
                for source in day.source_breakdown.values() {
                    for (model, usage) in &source.models {
                        *model_costs.entry(model).or_default() += usage.cost;
                    }
                }
            }
            let model = model_costs
                .into_iter()
                .max_by(|(name_a, cost_a), (name_b, cost_b)| {
                    cost_a.total_cmp(cost_b).then_with(|| name_b.cmp(name_a))
                })
                .map(|(name, _)| name.to_string());
            // Session rows only become available after the background scan.
            let count = (!data.sessions.is_empty()
                || data.models.iter().all(|model| model.session_count == 0))
            .then(|| {
                data.sessions
                    .iter()
                    .filter(|session| {
                        filters.includes_harness(&session.client)
                            && (filters.models.is_empty()
                                || session
                                    .models
                                    .iter()
                                    .any(|model| filters.includes_model(&model.display_name)))
                    })
                    .count()
            });
            (model, count)
        } else {
            (
                None,
                Some(
                    data.models
                        .iter()
                        .map(|model| model.session_count as usize)
                        .sum(),
                ),
            )
        };

        Self {
            max_cost: days.iter().map(|day| day.cost).fold(0.0, f64::max),
            max_tokens: days.iter().map(|day| day.tokens.total()).max().unwrap_or(0),
            daily,
            cache_scale,
            streaks,
            favorite_model,
            sessions,
        }
    }

    pub fn is_filtered(&self) -> bool {
        self.daily.is_some()
    }

    pub fn day<'a>(&'a self, data: &'a UsageData, date: NaiveDate) -> Option<&'a DailyUsage> {
        let days = self.daily.as_deref().unwrap_or_else(|| data.stats_days());
        let index = days
            .binary_search_by_key(&Reverse(date), |day| Reverse(day.date))
            .ok()?;
        days.get(index)
    }
}

fn filter_days(days: &[DailyUsage], filters: &StatsFilters) -> Vec<DailyUsage> {
    let mut filtered_days = Vec::new();
    for day in days {
        let mut filtered = DailyUsage {
            date: day.date,
            tokens: TokenBreakdown::default(),
            cost: 0.0,
            source_breakdown: BTreeMap::new(),
            message_count: 0,
            turn_count: 0,
        };

        for (harness, source) in &day.source_breakdown {
            if !filters.includes_harness(harness) {
                continue;
            }

            let mut matched = DailySourceInfo {
                tokens: TokenBreakdown::default(),
                cost: 0.0,
                models: BTreeMap::new(),
            };
            for (model, usage) in &source.models {
                if filters.includes_model(model) {
                    matched.tokens.merge(&usage.tokens);
                    matched.cost += usage.cost;
                    matched.models.insert(model.clone(), usage.clone());
                }
            }
            if !matched.models.is_empty() {
                filtered.tokens.merge(&matched.tokens);
                filtered.cost += matched.cost;
                filtered.source_breakdown.insert(harness.clone(), matched);
            }
        }
        if !filtered.source_breakdown.is_empty() {
            filtered_days.push(filtered);
        }
    }
    filtered_days
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CacheRateScale {
    pub min: f64,
    pub max: f64,
    pub low: f64,
    pub high: f64,
    fences: Option<(f64, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outlier {
    Low,
    High,
}

impl CacheRateScale {
    fn new(rates: impl Iterator<Item = f64>) -> Option<Self> {
        let mut rates: Vec<f64> = rates.collect();
        rates.sort_by(f64::total_cmp);
        let min = *rates.first()?;
        let max = *rates.last()?;
        if rates.len() < 4 {
            return Some(Self {
                min,
                max,
                low: min,
                high: max,
                fences: None,
            });
        }

        let quartile = |fraction: f64| {
            let index = (rates.len() - 1) as f64 * fraction;
            let floor = index.floor() as usize;
            rates[floor] + (rates[index.ceil() as usize] - rates[floor]) * index.fract()
        };
        let q1 = quartile(0.25);
        let q3 = quartile(0.75);
        let spread = 1.5 * (q3 - q1);
        let fences = (q1 - spread, q3 + spread);
        let low = rates[rates.partition_point(|rate| *rate < fences.0)];
        let high = rates[rates.partition_point(|rate| *rate <= fences.1) - 1];
        Some(Self {
            min,
            max,
            low,
            high,
            fences: Some(fences),
        })
    }

    pub fn outlier(self, rate: f64) -> Option<Outlier> {
        let (low, high) = self.fences?;
        if rate < low {
            Some(Outlier::Low)
        } else if rate > high {
            Some(Outlier::High)
        } else {
            None
        }
    }

    pub fn intensity(self, rate: f64) -> f64 {
        if self.low == self.high {
            return match rate.total_cmp(&self.low) {
                std::cmp::Ordering::Less => 0.0,
                std::cmp::Ordering::Equal => 0.5,
                std::cmp::Ordering::Greater => 1.0,
            };
        }
        ((rate - self.low) / (self.high - self.low)).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::data::DailyModelInfo;

    fn sample_day(day: u32, rows: &[(&str, &str, u64, u64, bool)]) -> DailyUsage {
        let mut daily = DailyUsage {
            date: NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
            tokens: TokenBreakdown::default(),
            cost: 0.0,
            source_breakdown: BTreeMap::new(),
            message_count: 0,
            turn_count: 0,
        };
        for &(harness, model, input, cache_read, incomplete) in rows {
            let source = daily
                .source_breakdown
                .entry(harness.to_string())
                .or_insert_with(|| DailySourceInfo {
                    tokens: TokenBreakdown::default(),
                    cost: 0.0,
                    models: BTreeMap::new(),
                });
            let tokens = TokenBreakdown {
                input,
                cache_read,
                cache_hit_rate_incomplete: incomplete,
                ..TokenBreakdown::default()
            };
            let cost = (input + cache_read) as f64;
            source.tokens.merge(&tokens);
            source.cost += cost;
            source.models.insert(
                model.to_string(),
                DailyModelInfo {
                    provider: "test".to_string(),
                    display_name: model.to_string(),
                    color_key: model.to_string(),
                    tokens: tokens.clone(),
                    cost,
                    messages: 1,
                    performance: Default::default(),
                },
            );
            daily.tokens.merge(&tokens);
            daily.cost += cost;
        }
        daily
    }

    #[test]
    fn cache_heatmap_uses_observed_inliers_and_marks_both_outlier_directions() {
        let scale =
            CacheRateScale::new([0.0, 0.70, 0.71, 0.72, 0.73, 0.74, 1.0].into_iter()).unwrap();
        assert_eq!((scale.min, scale.max), (0.0, 1.0));
        assert_eq!((scale.low, scale.high), (0.70, 0.74));
        assert_eq!(scale.outlier(0.0), Some(Outlier::Low));
        assert_eq!(scale.outlier(1.0), Some(Outlier::High));
        assert_eq!(scale.outlier(0.72), None);
        assert_eq!(scale.intensity(0.70), 0.0);
        assert_eq!(scale.intensity(0.74), 1.0);
    }

    #[test]
    fn cache_heatmap_retains_a_real_zero_and_handles_a_flat_or_small_population() {
        let zero = CacheRateScale::new([0.0; 5].into_iter()).unwrap();
        assert_eq!(zero.outlier(0.0), None);
        assert_eq!(zero.intensity(0.0), 0.5);
        let sparse = CacheRateScale::new([0.0, 0.95, 1.0].into_iter()).unwrap();
        assert_eq!(sparse.outlier(0.0), None);
        assert_eq!((sparse.low, sparse.high), (0.0, 1.0));
    }

    #[test]
    fn filters_intersect_without_merging_other_harnesses_or_rebasing_the_scale() {
        let data = UsageData {
            daily: vec![
                sample_day(
                    3,
                    &[
                        ("codex", "gpt", 1, 9, false),
                        ("codex", "other", 10, 0, true),
                        ("pi", "gpt", 60, 30, false),
                        ("claude", "gpt", 5, 5, false),
                    ],
                ),
                sample_day(2, &[("codex", "gpt", 10, 0, false)]),
                sample_day(1, &[("pi", "gpt", 0, 100, false)]),
            ],
            ..UsageData::default()
        };
        let mut stats = StatsState::default();
        let unfiltered = stats.scope(&data);
        let date = data.daily[0].date;
        stats.selection.borrow_mut().filters = StatsFilters {
            harnesses: BTreeSet::from(["codex".to_string(), "pi".to_string()]),
            models: BTreeSet::from(["gpt".to_string()]),
        };
        let scope = stats.scope(&data);
        let day = scope.day(&data, date).unwrap();
        assert_eq!(day.tokens.total(), 100);
        assert_eq!(day.cost, 100.0);
        assert_eq!(day.tokens.cache_hit_rate(), Some(0.39));
        assert_eq!(day.source_breakdown.len(), 2);
        assert_eq!(
            scope.cache_scale.unwrap().low,
            unfiltered.cache_scale.unwrap().low
        );
        assert_eq!(
            scope.cache_scale.unwrap().high,
            unfiltered.cache_scale.unwrap().high
        );
    }

    #[test]
    fn complete_filtered_rows_get_a_scale_even_when_no_global_day_is_complete() {
        let data = UsageData {
            daily: vec![sample_day(
                1,
                &[("pi", "gpt", 10, 0, false), ("codex", "gpt", 10, 0, true)],
            )],
            ..UsageData::default()
        };
        let mut stats = StatsState::default();
        assert_eq!(stats.scope(&data).cache_scale.unwrap().min, 0.0);
        stats
            .selection
            .borrow_mut()
            .filters
            .harnesses
            .insert("pi".to_string());
        let scope = stats.scope(&data);
        let day = scope.day(&data, data.daily[0].date).unwrap();
        assert_eq!(day.tokens.cache_hit_rate(), Some(0.0));
    }
    #[test]
    fn mouse_pickers_filter_the_rendered_day_detail() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};

        use crate::tui::app::{App, ClickAction, Tab, TuiConfig};
        use crate::tui::data::{ContributionDay, GraphData};
        use crate::tui::i18n::TuiLanguage;
        use crate::tui::ui;

        let daily = sample_day(
            3,
            &[
                ("codex", "gpt", 1, 9, false),
                ("pi", "gpt", 60, 30, false),
                ("zed", "gemini", 2, 8, false),
            ],
        );
        let graph_day = ContributionDay {
            date: daily.date,
            tokens: daily.tokens.total(),
            cost: daily.cost,
            intensity: 1.0,
        };
        let data = UsageData {
            daily: vec![daily],
            graph: Some(GraphData {
                weeks: vec![vec![Some(graph_day)]],
            }),
            ..UsageData::default()
        };
        let mut app = App::new_with_cached_data(
            TuiConfig {
                initial_tab: Some(Tab::Stats),
                ..TuiConfig::default()
            },
            Some(data),
        )
        .unwrap();
        app.settings.tui_language = TuiLanguage::En;

        let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
            terminal.draw(|frame| ui::render(frame, app)).unwrap();
        };
        let click = |app: &mut App, column, row| {
            app.handle_mouse_event(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        };
        let button = |app: &App, picker| -> Rect {
            app.click_areas
                .iter()
                .find_map(|area| match area.action {
                    ClickAction::StatsPicker {
                        picker: kind,
                        anchor,
                    } if kind == picker => Some(anchor),
                    _ => None,
                })
                .unwrap()
        };
        draw(&mut terminal, &mut app);
        let metric = button(&app, StatsPicker::Metric);
        click(&mut app, metric.x, metric.y);
        draw(&mut terminal, &mut app);
        click(&mut app, metric.x + 1, metric.bottom() + 3);
        assert_eq!(
            app.stats.selection.borrow().metric,
            GraphMetric::CacheHitRate
        );

        draw(&mut terminal, &mut app);
        let harness = button(&app, StatsPicker::Harness);
        click(&mut app, harness.x, harness.y);
        draw(&mut terminal, &mut app);
        click(&mut app, harness.x + 1, harness.bottom() + 3);
        click(&mut app, harness.x + 1, harness.bottom() + 4);
        assert_eq!(
            app.stats.selection.borrow().filters.harnesses,
            BTreeSet::from(["codex".to_string(), "pi".to_string()]),
        );
        click(&mut app, 0, 0);

        draw(&mut terminal, &mut app);
        let model = button(&app, StatsPicker::Model);
        click(&mut app, model.x, model.y);
        draw(&mut terminal, &mut app);
        click(&mut app, model.x + 1, model.bottom() + 3);
        assert_eq!(
            app.stats.selection.borrow().filters.models,
            BTreeSet::from(["gpt".to_string()])
        );
        click(&mut app, 0, 0);

        draw(&mut terminal, &mut app);
        let cell = app
            .click_areas
            .iter()
            .find(|area| matches!(area.action, ClickAction::GraphCell { .. }))
            .unwrap()
            .rect;
        click(&mut app, cell.x, cell.y);
        draw(&mut terminal, &mut app);
        let render: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(render.contains("Cache hit rate 39.00%"), "{render}");
        assert!(!render.contains("gemini"));
    }
}

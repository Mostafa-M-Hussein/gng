//! TRUE STRATEGY (generic form): the swappable behavior is a generic `impl Trait`
//! type parameter held as a single field, delegated to. Static dispatch variant.

pub trait SortStrategy {
    fn sort(&self, data: &mut [i64]);
    fn label(&self) -> &'static str;
}

pub struct QuickSort;
impl SortStrategy for QuickSort {
    fn sort(&self, data: &mut [i64]) {
        data.sort_unstable();
    }
    fn label(&self) -> &'static str {
        "quicksort"
    }
}

pub struct InsertionSort;
impl SortStrategy for InsertionSort {
    fn sort(&self, data: &mut [i64]) {
        for i in 1..data.len() {
            let mut j = i;
            while j > 0 && data[j - 1] > data[j] {
                data.swap(j - 1, j);
                j -= 1;
            }
        }
    }
    fn label(&self) -> &'static str {
        "insertion"
    }
}

/// Context: holds ONE sort strategy as a generic field bound by the trait, delegates.
pub struct Sorter<S: SortStrategy> {
    strategy: S,
    runs: u32,
}

impl<S: SortStrategy> Sorter<S> {
    pub fn new(strategy: S) -> Self {
        Self { strategy, runs: 0 }
    }

    pub fn apply(&mut self, data: &mut [i64]) {
        self.strategy.sort(data);
        self.runs += 1;
    }

    pub fn strategy_label(&self) -> &'static str {
        self.strategy.label()
    }
}

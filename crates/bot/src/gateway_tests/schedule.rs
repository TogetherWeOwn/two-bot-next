pub(crate) struct Schedule<T>(Vec<T>);

impl<T: Copy> Schedule<T> {
    pub(crate) fn new(steps: impl IntoIterator<Item = T>) -> Self {
        Self(steps.into_iter().collect())
    }

    pub(crate) fn repeat(&mut self, step: usize) {
        self.0.insert(step + 1, self.0[step]);
    }

    pub(crate) fn swap(&mut self, first: usize, second: usize) {
        self.0.swap(first, second);
    }

    pub(crate) fn stop_after(&self, count: usize) -> (&[T], &[T]) {
        self.0.split_at(count)
    }
}

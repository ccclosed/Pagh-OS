//! Индексы физических кадров. Хранилище даёт PMM до инициализации кучи.
//! Единица означает свободный кадр; биты после `len` всегда нулевые.

const BITS: usize = u64::BITS as usize;

pub struct FrameBitmap<'a> {
    words: &'a mut [u64],
    len: usize,
    free: usize,
    // Все слова до этого индекса пусты. При возврате кадра граница отступает.
    first: usize,
}

impl<'a> FrameBitmap<'a> {
    pub fn words_for(frames: usize) -> usize {
        frames.div_ceil(BITS)
    }

    /// Начальное состояние: все кадры заняты. Доступные диапазоны добавляет PMM.
    pub fn new(words: &'a mut [u64], len: usize) -> Self {
        let words = &mut words[..Self::words_for(len)];
        words.fill(0);
        Self {
            first: words.len(),
            words,
            len,
            free: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn free_count(&self) -> usize {
        self.free
    }

    /// `false` при повторном возврате или индексе вне карты.
    pub fn release(&mut self, index: usize) -> bool {
        if index >= self.len {
            return false;
        }
        let word = index / BITS;
        let mask = 1 << (index % BITS);
        if self.words[word] & mask != 0 {
            return false;
        }
        self.words[word] |= mask;
        self.first = self.first.min(word);
        self.free += 1;
        true
    }

    /// Первый подходящий непрерывный диапазон. До нахождения всего диапазона
    /// биты не меняются, поэтому неудачный запрос не требует отката.
    pub fn allocate(&mut self, count: usize) -> Option<usize> {
        if count == 0 || count > self.free {
            return None;
        }
        let skip = self.words[self.first..]
            .iter()
            .position(|&word| word != 0)?;
        self.first += skip;
        let word = self.words[self.first];
        let first_bit = self.first * BITS + word.trailing_zeros() as usize;
        if count == 1 {
            self.words[self.first] = word & (word - 1);
            self.free -= 1;
            return Some(first_bit);
        }

        let mut run = 0;
        for index in first_bit..self.len {
            if self.words[index / BITS] & (1 << (index % BITS)) == 0 {
                run = 0;
                continue;
            }
            run += 1;
            if run == count {
                let start = index + 1 - count;
                for i in start..=index {
                    self.words[i / BITS] &= !(1 << (i % BITS));
                }
                self.free -= count;
                return Some(start);
            }
        }
        None
    }
}

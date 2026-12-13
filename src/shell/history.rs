//! `History`: ограниченный ring-буфер прошлых команд с recall вверх/вниз,

use alloc::collections::VecDeque;
use alloc::string::String;

/// Максимальное число хранимых записей истории. Вместе с `MAX_CMD_LEN` (256)
const CAP: usize = 64;

/// Ограниченный ring-буфер прошлых командных строк с recall вверх/вниз и
#[allow(dead_code)]
pub struct History {
    /// Хранимые строки, старейшая в начале, новейшая в конце. Длина `<= CAP`.
    entries: VecDeque<String>,
    /// `None` = редактируется живая строка; `Some(i)` = навигация, `i` считается
    nav: Option<usize>,
    /// Текущая строка, отложенная при первом `recall_prev`, чтобы проход
    saved: String,
}

#[allow(dead_code)]
impl History {
    /// Создать пустую историю без активной навигации.
    pub fn new() -> Self {
        History {
            entries: VecDeque::new(),
            nav: None,
            saved: String::new(),
        }
    }

    /// Записать командную строку (R2.1, R2.4, R2.5).
    pub fn push(&mut self, line: &str) {
        if line.is_empty() {
            // Всё равно оставить навигацию в чистом состоянии на Enter.
            self.nav = None;
            self.saved.clear();
            return;
        }

        // Дедуп подряд идущих: пропустить, если совпадает с новейшей записью.
        if self.entries.back().map(|s| s.as_str()) != Some(line) {
            self.entries.push_back(String::from(line));
            if self.entries.len() > CAP {
                self.entries.pop_front();
            }
        }

        self.nav = None;
        self.saved.clear();
    }

    /// Перейти к СТАРЫМ записям (клавиша Up, R2.2).
    pub fn recall_prev(&mut self, current: &str) -> Option<&str> {
        if self.entries.is_empty() {
            return None;
        }

        let next_idx = match self.nav {
            None => {
                // Первый recall: отложить живую строку и выбрать новейшую.
                self.saved.clear();
                self.saved.push_str(current);
                0
            }
            Some(i) => {
                // Уже на старейшей записи: старее нечего показать.
                if i + 1 >= self.entries.len() {
                    return None;
                }
                i + 1
            }
        };

        self.nav = Some(next_idx);
        // Отобразить newest-relative индекс в индекс VecDeque (новейшая в конце).
        let vec_idx = self.entries.len() - 1 - next_idx;
        self.entries.get(vec_idx).map(|s| s.as_str())
    }

    /// Перейти к НОВЫМ записям (клавиша Down, R2.3).
    pub fn recall_next(&mut self) -> Option<&str> {
        match self.nav {
            None => None,
            Some(0) => {
                // За новейшей записью: назад к живой строке.
                self.nav = None;
                None
            }
            Some(i) => {
                let next_idx = i - 1;
                self.nav = Some(next_idx);
                let vec_idx = self.entries.len() - 1 - next_idx;
                self.entries.get(vec_idx).map(|s| s.as_str())
            }
        }
    }

    /// Сбросить состояние навигации (вызывается на Enter). Очищает активную
    pub fn reset_nav(&mut self) {
        self.nav = None;
        self.saved.clear();
    }

    /// Текущая строка, отложенная при первом `recall_prev`. Нужна вызывающему,
    pub fn saved_line(&self) -> &str {
        &self.saved
    }
}

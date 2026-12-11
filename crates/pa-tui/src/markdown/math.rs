//! Inline LaTeX math (`$...$`) detection and Unicode rendering.

#[derive(Clone, Copy)]
enum ScriptKind {
    Super,
    Sub,
}

/// Match an inline LaTeX math span `$...$` starting at `start` (where `bytes[start] == '$'`).
/// Returns the Unicode-rendered text and the char index immediately after the closing `$`.
pub(super) fn inline_math_at(bytes: &[char], start: usize) -> Option<(String, usize)> {
    debug_assert_eq!(bytes[start], '$');
    let first = *bytes.get(start + 1)?;
    if first == '$' || first.is_whitespace() {
        return None;
    }

    // Stop at the first unescaped `$`; an inline math span never contains a raw `$`,
    // and never swallows an inline code span.
    let mut j = start + 1;
    let mut close = None;
    while j < bytes.len() {
        let ch = bytes[j];
        if ch == '\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if ch == '`' {
            return None;
        }
        if ch == '$' {
            close = Some(j);
            break;
        }
        j += 1;
    }

    let close = close?;
    if close == start + 1 || bytes[close - 1].is_whitespace() {
        return None;
    }
    if bytes
        .get(close + 1)
        .is_some_and(|next| *next == '$' || next.is_ascii_digit())
    {
        return None;
    }

    let inner = &bytes[start + 1..close];
    let has_latex_cmd = inner
        .windows(2)
        .any(|w| w[0] == '\\' && w[1].is_ascii_alphabetic());
    if !has_latex_cmd {
        // Without a LaTeX command, reject word-embedded or adjacent `$VAR`/`${VAR}`/`$(cmd)`
        // pairs (e.g. `$HOME/$PATH`, `$100 ($x \le 5$)`).
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            return None;
        }
        if bytes.get(close + 1).is_some_and(|next| {
            next.is_ascii_alphabetic() || matches!(*next, '_' | '{' | '(' | '\\')
        }) {
            return None;
        }
    }

    let mut rendered = String::with_capacity(inner.len());
    render_math_slice(inner, &mut rendered, 0);
    Some((rendered, close + 1))
}

const MAX_MATH_DEPTH: usize = 32;

fn render_math_slice(chars: &[char], out: &mut String, depth: usize) {
    if depth >= MAX_MATH_DEPTH {
        out.extend(chars.iter().copied());
        return;
    }
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '{' | '}' => {
                i += 1;
            }
            '^' | '_' => {
                let kind = if chars[i] == '^' {
                    ScriptKind::Super
                } else {
                    ScriptKind::Sub
                };
                let marker = chars[i];
                i += 1;
                let Some(arg) = read_math_arg(chars, &mut i) else {
                    out.push(marker);
                    continue;
                };
                let mut rendered = String::new();
                render_math_slice(arg, &mut rendered, depth + 1);
                if rendered.is_empty() {
                    continue;
                }
                if matches!(kind, ScriptKind::Super) && rendered.chars().all(|c| c == '′') {
                    out.push_str(&rendered);
                } else if let Some(script) = map_script(kind, &rendered) {
                    out.push_str(&script);
                } else {
                    out.push(marker);
                    push_grouped(out, &rendered);
                }
            }
            '\\' => {
                if i + 1 >= chars.len() {
                    out.push('\\');
                    i += 1;
                    continue;
                }
                if !chars[i + 1].is_ascii_alphabetic() {
                    let sym = chars[i + 1];
                    i += 2;
                    match sym {
                        '{' | '}' | '%' | '$' | '_' | '&' | '#' => out.push(sym),
                        '|' => out.push('‖'),
                        ',' | ':' | ';' | ' ' | '\\' => out.push(' '),
                        '!' => {}
                        _ => {
                            out.push('\\');
                            out.push(sym);
                        }
                    }
                    continue;
                }
                let cmd_start = i + 1;
                let mut cmd_end = cmd_start;
                while cmd_end < chars.len() && chars[cmd_end].is_ascii_alphabetic() {
                    cmd_end += 1;
                }
                let cmd: String = chars[cmd_start..cmd_end].iter().collect();
                i = cmd_end;

                match cmd.as_str() {
                    "frac" | "dfrac" | "tfrac" => {
                        let saved = i;
                        if let (Some(num_arg), Some(den_arg)) =
                            (read_math_arg(chars, &mut i), read_math_arg(chars, &mut i))
                        {
                            let mut num = String::new();
                            let mut den = String::new();
                            render_math_slice(num_arg, &mut num, depth + 1);
                            render_math_slice(den_arg, &mut den, depth + 1);
                            push_grouped(out, &num);
                            out.push('/');
                            push_grouped(out, &den);
                        } else {
                            i = saved;
                            out.push('\\');
                            out.push_str(&cmd);
                        }
                    }
                    "sqrt" => {
                        let saved = i;
                        while i < chars.len() && chars[i] == ' ' {
                            i += 1;
                        }
                        let mut root_prefix = String::new();
                        if let Some(end) = (chars.get(i) == Some(&'['))
                            .then(|| (i + 1..chars.len()).find(|&k| chars[k] == ']'))
                            .flatten()
                        {
                            let mut degree = String::new();
                            render_math_slice(&chars[i + 1..end], &mut degree, depth + 1);
                            if let Some(sup) = map_script(ScriptKind::Super, &degree) {
                                root_prefix = sup;
                            } else if !degree.is_empty() {
                                root_prefix = format!("^({degree})");
                            }
                            i = end + 1;
                        }
                        if let Some(arg) = read_math_arg(chars, &mut i) {
                            let mut inner = String::new();
                            render_math_slice(arg, &mut inner, depth + 1);
                            out.push_str(&root_prefix);
                            out.push('√');
                            push_grouped(out, &inner);
                        } else {
                            i = saved;
                            out.push('√');
                        }
                    }
                    "mathbb" => {
                        if let Some(arg) = read_math_arg(chars, &mut i) {
                            if arg.len() == 1 {
                                let mapped = match arg[0] {
                                    'C' => Some('ℂ'),
                                    'E' => Some('𝔼'),
                                    'H' => Some('ℍ'),
                                    'N' => Some('ℕ'),
                                    'P' => Some('ℙ'),
                                    'Q' => Some('ℚ'),
                                    'R' => Some('ℝ'),
                                    'Z' => Some('ℤ'),
                                    _ => None,
                                };
                                if let Some(ch) = mapped {
                                    out.push(ch);
                                    continue;
                                }
                            }
                            render_math_slice(arg, out, depth + 1);
                        }
                    }
                    "text" | "textrm" | "textit" | "textbf" | "texttt" => {
                        if let Some(arg) = read_math_arg(chars, &mut i) {
                            let mut k = 0;
                            while k < arg.len() {
                                if arg[k] == '\\'
                                    && k + 1 < arg.len()
                                    && matches!(arg[k + 1], '{' | '}' | '%' | '$' | '_' | '&' | '#')
                                {
                                    out.push(arg[k + 1]);
                                    k += 2;
                                } else if arg[k] == '{' || arg[k] == '}' {
                                    k += 1;
                                } else {
                                    out.push(arg[k]);
                                    k += 1;
                                }
                            }
                        }
                    }
                    "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "mathcal"
                    | "mathfrak" | "operatorname" | "boldsymbol" | "bm" => {
                        if let Some(arg) = read_math_arg(chars, &mut i) {
                            render_math_slice(arg, out, depth + 1);
                        }
                    }
                    "left" | "right" => {
                        while i < chars.len() && chars[i] == ' ' {
                            i += 1;
                        }
                        if chars.get(i) == Some(&'.') {
                            i += 1;
                        }
                    }
                    "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr"
                    | "biggl" | "biggr" | "displaystyle" | "textstyle" | "scriptstyle"
                    | "limits" | "nolimits" => {
                        while i < chars.len() && chars[i] == ' ' {
                            i += 1;
                        }
                    }
                    "not" => {
                        while i < chars.len() && chars[i] == ' ' {
                            i += 1;
                        }
                        if chars.get(i) == Some(&'=') {
                            out.push('≠');
                            i += 1;
                        } else if chars[i..].starts_with(&['\\', 'i', 'n'])
                            && !chars.get(i + 3).is_some_and(char::is_ascii_alphabetic)
                        {
                            out.push('∉');
                            i += 3;
                        } else {
                            out.push('¬');
                        }
                    }
                    // Arrows
                    "to" | "rightarrow" | "longrightarrow" => out.push('→'),
                    "leftarrow" | "gets" | "longleftarrow" => out.push('←'),
                    "leftrightarrow" | "longleftrightarrow" => out.push('↔'),
                    "Rightarrow" | "implies" | "Longrightarrow" => out.push('⇒'),
                    "Leftarrow" | "impliedby" | "Longleftarrow" => out.push('⇐'),
                    "Leftrightarrow" | "iff" | "Longleftrightarrow" => out.push('⇔'),
                    "mapsto" | "longmapsto" => out.push('↦'),
                    "uparrow" => out.push('↑'),
                    "downarrow" => out.push('↓'),
                    "updownarrow" => out.push('↕'),
                    "Uparrow" => out.push('⇑'),
                    "Downarrow" => out.push('⇓'),
                    "Updownarrow" => out.push('⇕'),
                    "nearrow" => out.push('↗'),
                    "searrow" => out.push('↘'),
                    "swarrow" => out.push('↙'),
                    "nwarrow" => out.push('↖'),
                    "hookrightarrow" => out.push('↪'),
                    "hookleftarrow" => out.push('↩'),
                    "rightleftharpoons" => out.push('⇌'),
                    // Relations
                    "le" | "leq" | "leqslant" => out.push('≤'),
                    "ge" | "geq" | "geqslant" => out.push('≥'),
                    "ne" | "neq" => out.push('≠'),
                    "approx" => out.push('≈'),
                    "equiv" => out.push('≡'),
                    "sim" => out.push('∼'),
                    "simeq" => out.push('≃'),
                    "cong" => out.push('≅'),
                    "propto" => out.push('∝'),
                    "ll" => out.push('≪'),
                    "gg" => out.push('≫'),
                    "prec" => out.push('≺'),
                    "succ" => out.push('≻'),
                    "preceq" => out.push('≼'),
                    "succeq" => out.push('≽'),
                    "perp" | "bot" => out.push('⊥'),
                    "top" => out.push('⊤'),
                    "parallel" => out.push('∥'),
                    "mid" => out.push('∣'),
                    "models" => out.push('⊨'),
                    "vdash" => out.push('⊢'),
                    "dashv" => out.push('⊣'),
                    "coloneqq" => out.push('≔'),
                    "eqqcolon" => out.push('≕'),
                    // Binary operators
                    "times" => out.push('×'),
                    "cdot" | "cdotp" => out.push('·'),
                    "div" => out.push('÷'),
                    "pm" => out.push('±'),
                    "mp" => out.push('∓'),
                    "circ" => out.push('∘'),
                    "bullet" => out.push('•'),
                    "star" => out.push('⋆'),
                    "ast" => out.push('∗'),
                    "oplus" => out.push('⊕'),
                    "otimes" => out.push('⊗'),
                    "ominus" => out.push('⊖'),
                    "odot" => out.push('⊙'),
                    "wedge" | "land" => out.push('∧'),
                    "vee" | "lor" => out.push('∨'),
                    "neg" | "lnot" => out.push('¬'),
                    "setminus" => out.push('∖'),
                    "dagger" => out.push('†'),
                    "ddagger" => out.push('‡'),
                    // Set theory & logic
                    "in" => out.push('∈'),
                    "notin" => out.push('∉'),
                    "ni" | "owns" => out.push('∋'),
                    "subset" => out.push('⊂'),
                    "supset" => out.push('⊃'),
                    "subseteq" => out.push('⊆'),
                    "supseteq" => out.push('⊇'),
                    "subsetneq" => out.push('⊊'),
                    "supsetneq" => out.push('⊋'),
                    "cup" | "bigcup" => out.push('∪'),
                    "cap" | "bigcap" => out.push('∩'),
                    "emptyset" | "varnothing" => out.push('∅'),
                    "forall" => out.push('∀'),
                    "exists" => out.push('∃'),
                    "nexists" => out.push('∄'),
                    "therefore" => out.push('∴'),
                    "because" => out.push('∵'),
                    // Calculus, big operators & misc symbols
                    "infty" => out.push('∞'),
                    "sum" => out.push('∑'),
                    "prod" => out.push('∏'),
                    "coprod" => out.push('∐'),
                    "int" => out.push('∫'),
                    "iint" => out.push('∬'),
                    "iiint" => out.push('∭'),
                    "oint" => out.push('∮'),
                    "partial" => out.push('∂'),
                    "nabla" => out.push('∇'),
                    "ldots" | "dots" | "dotsc" | "dotsb" | "dotsm" | "dotsi" => out.push('…'),
                    "cdots" => out.push('⋯'),
                    "vdots" => out.push('⋮'),
                    "ddots" => out.push('⋱'),
                    "prime" => out.push('′'),
                    "angle" => out.push('∠'),
                    "degree" => out.push('°'),
                    "ell" => out.push('ℓ'),
                    "hbar" => out.push('ℏ'),
                    "Re" => out.push('ℜ'),
                    "Im" => out.push('ℑ'),
                    "wp" => out.push('℘'),
                    "aleph" => out.push('ℵ'),
                    "checkmark" => out.push('✓'),
                    "langle" => out.push('⟨'),
                    "rangle" => out.push('⟩'),
                    "lceil" => out.push('⌈'),
                    "rceil" => out.push('⌉'),
                    "lfloor" => out.push('⌊'),
                    "rfloor" => out.push('⌋'),
                    "lvert" | "rvert" | "vert" => out.push('|'),
                    "lVert" | "rVert" | "Vert" => out.push('‖'),
                    // Greek lowercase
                    "alpha" => out.push('α'),
                    "beta" => out.push('β'),
                    "gamma" => out.push('γ'),
                    "delta" => out.push('δ'),
                    "epsilon" => out.push('ϵ'),
                    "varepsilon" => out.push('ε'),
                    "zeta" => out.push('ζ'),
                    "eta" => out.push('η'),
                    "theta" => out.push('θ'),
                    "vartheta" => out.push('ϑ'),
                    "iota" => out.push('ι'),
                    "kappa" => out.push('κ'),
                    "lambda" => out.push('λ'),
                    "mu" => out.push('μ'),
                    "nu" => out.push('ν'),
                    "xi" => out.push('ξ'),
                    "pi" => out.push('π'),
                    "varpi" => out.push('ϖ'),
                    "rho" => out.push('ρ'),
                    "varrho" => out.push('ϱ'),
                    "sigma" => out.push('σ'),
                    "varsigma" => out.push('ς'),
                    "tau" => out.push('τ'),
                    "upsilon" => out.push('υ'),
                    "phi" => out.push('ϕ'),
                    "varphi" => out.push('φ'),
                    "chi" => out.push('χ'),
                    "psi" => out.push('ψ'),
                    "omega" => out.push('ω'),
                    // Greek uppercase
                    "Gamma" => out.push('Γ'),
                    "Delta" => out.push('Δ'),
                    "Theta" => out.push('Θ'),
                    "Lambda" => out.push('Λ'),
                    "Xi" => out.push('Ξ'),
                    "Pi" => out.push('Π'),
                    "Sigma" => out.push('Σ'),
                    "Upsilon" => out.push('Υ'),
                    "Phi" => out.push('Φ'),
                    "Psi" => out.push('Ψ'),
                    "Omega" => out.push('Ω'),
                    // Spacing commands
                    "quad" => out.push_str("  "),
                    "qquad" => out.push_str("    "),
                    "enspace" | "space" | "thinspace" | "medspace" | "thickspace" => {
                        out.push(' ');
                    }
                    // Standard math operator names
                    "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos"
                    | "arctan" | "sinh" | "cosh" | "tanh" | "log" | "ln" | "exp" | "lim"
                    | "sup" | "inf" | "min" | "max" | "arg" | "argmin" | "argmax" | "det"
                    | "dim" | "gcd" | "hom" | "ker" | "deg" | "Pr" | "mod" | "bmod" | "pmod" => {
                        out.push_str(&cmd);
                    }
                    _ => {
                        out.push('\\');
                        out.push_str(&cmd);
                    }
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
}

/// Read one LaTeX argument: a balanced `{...}` group, a single `\cmd` token, or one char.
fn read_math_arg<'a>(chars: &'a [char], i: &mut usize) -> Option<&'a [char]> {
    while *i < chars.len() && chars[*i] == ' ' {
        *i += 1;
    }
    if *i >= chars.len() {
        return None;
    }
    if chars[*i] == '{' {
        let content_start = *i + 1;
        let mut depth = 1usize;
        let mut j = content_start;
        while j < chars.len() && depth > 0 {
            if chars[j] == '\\' && j + 1 < chars.len() && matches!(chars[j + 1], '{' | '}') {
                j += 2;
                continue;
            }
            if chars[j] == '{' {
                depth += 1;
            } else if chars[j] == '}' {
                depth -= 1;
            }
            j += 1;
        }
        *i = j;
        let content_end = if depth == 0 { j - 1 } else { j };
        return Some(&chars[content_start..content_end]);
    }
    if chars[*i] == '\\' {
        let start = *i;
        *i += 1;
        if *i < chars.len() && chars[*i].is_ascii_alphabetic() {
            while *i < chars.len() && chars[*i].is_ascii_alphabetic() {
                *i += 1;
            }
        } else if *i < chars.len() {
            *i += 1;
        }
        return Some(&chars[start..*i]);
    }
    let start = *i;
    *i += 1;
    Some(&chars[start..*i])
}

/// Map `text` to Unicode superscript or subscript characters if every char has a clean mapping.
fn map_script(kind: ScriptKind, text: &str) -> Option<String> {
    let mut mapped = String::with_capacity(text.len());
    for ch in text.chars() {
        let sub = match kind {
            ScriptKind::Super => match ch {
                '0' => '⁰',
                '1' => '¹',
                '2' => '²',
                '3' => '³',
                '4' => '⁴',
                '5' => '⁵',
                '6' => '⁶',
                '7' => '⁷',
                '8' => '⁸',
                '9' => '⁹',
                '+' => '⁺',
                '-' => '⁻',
                '=' => '⁼',
                '(' => '⁽',
                ')' => '⁾',
                'n' => 'ⁿ',
                'i' => 'ⁱ',
                _ => return None,
            },
            ScriptKind::Sub => match ch {
                '0' => '₀',
                '1' => '₁',
                '2' => '₂',
                '3' => '₃',
                '4' => '₄',
                '5' => '₅',
                '6' => '₆',
                '7' => '₇',
                '8' => '₈',
                '9' => '₉',
                '+' => '₊',
                '-' => '₋',
                '=' => '₌',
                '(' => '₍',
                ')' => '₎',
                'a' => 'ₐ',
                'e' => 'ₑ',
                'h' => 'ₕ',
                'i' => 'ᵢ',
                'j' => 'ⱼ',
                'k' => 'ₖ',
                'l' => 'ₗ',
                'm' => 'ₘ',
                'n' => 'ₙ',
                'o' => 'ₒ',
                'p' => 'ₚ',
                'r' => 'ᵣ',
                's' => 'ₛ',
                't' => 'ₜ',
                'u' => 'ᵤ',
                'v' => 'ᵥ',
                'x' => 'ₓ',
                _ => return None,
            },
        };
        mapped.push(sub);
    }
    Some(mapped)
}

/// Emit `text`, wrapping compound expressions in parentheses unless already parenthesized.
fn push_grouped(out: &mut String, text: &str) {
    let simple = text.chars().count() <= 1 || text.chars().all(|c| c.is_ascii_digit());
    let already_wrapped = !simple && {
        let mut chars = text.chars();
        if chars.next() == Some('(') && chars.next_back() == Some(')') {
            let mut depth = 0usize;
            let mut balanced = true;
            for ch in chars {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        if depth == 0 {
                            balanced = false;
                            break;
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
            }
            balanced && depth == 0
        } else {
            false
        }
    };
    if simple || already_wrapped {
        out.push_str(text);
    } else {
        out.push('(');
        out.push_str(text);
        out.push(')');
    }
}

#[cfg(test)]
mod tests {
    use super::inline_math_at;

    #[test]
    fn sqrt_preserves_unmappable_root_degree() {
        let chars: Vec<char> = r"$\sqrt[k]{x}$".chars().collect();
        let (rendered, _) = inline_math_at(&chars, 0).expect("should parse");
        assert_eq!(rendered, "^(k)√x");

        let chars_alpha: Vec<char> = r"$\sqrt[\alpha]{x}$".chars().collect();
        let (rendered_alpha, _) = inline_math_at(&chars_alpha, 0).expect("should parse");
        assert_eq!(rendered_alpha, "^(α)√x");
    }

    #[test]
    fn deeply_nested_mathrm_does_not_overflow_stack() {
        let mut s = String::from("$");
        for _ in 0..512 {
            s.push_str(r"\mathrm{");
        }
        s.push('x');
        for _ in 0..512 {
            s.push('}');
        }
        s.push('$');
        let chars: Vec<char> = s.chars().collect();
        let (rendered, _) = inline_math_at(&chars, 0).expect("should parse without overflow");
        assert!(rendered.contains('x'));
    }
}

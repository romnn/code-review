use crate::error::ParseError;
use crate::token::{Token, Tokens};

/// Parses a whole expression.
pub fn expression(tokens: &mut Tokens) -> Result<Expr, ParseError> {
    let left = term(tokens)?;
    binary(tokens, left, 0)
}

fn binary(tokens: &mut Tokens, mut left: Expr, min: u8) -> Result<Expr, ParseError> {
    while let Some(Token::Operator(op)) = tokens.peek() {
        let op = *op;
        if op.precedence() < min {
            break;
        }
        tokens.next();
        let mut right = term(tokens)?;
        while let Some(Token::Operator(next)) = tokens.peek() {
            if next.precedence() <= op.precedence() {
                break;
            }
            right = binary(tokens, right, next.precedence())?;
        }
        left = Expr::Binary(Box::new(left), op, Box::new(right));
    }
    Ok(left)
}

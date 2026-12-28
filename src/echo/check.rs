//! Refuse a script before it runs when a call in it can't work.
//! Koto is dynamic, so this only reports names that appear nowhere else in the
//! script, and tool paths written as plain strings. The rest fails at run time.
use crate::tools::Tools;
use koto::parser::{Ast, AstIndex, ChainNode, Node, Parser, StringContents};
use std::{collections::HashSet, sync::atomic::AtomicBool};

pub(super) fn check(
    script: &str,
    defined: impl Fn(&str) -> bool,
    tools: Option<&Tools>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    // Koto reports syntax faults itself, also before anything runs.
    let Ok(ast) = Parser::parse(script) else {
        return Ok(());
    };
    let mut calls = Vec::new();
    let mut roots = HashSet::new();
    for node in ast.nodes() {
        if let Node::Chain((ChainNode::Root(root), Some(next))) = &node.node
            && let Node::Id(name, _) = &ast.node(*root).node
            && let Node::Chain((ChainNode::Call { args, .. }, _)) = &ast.node(*next).node
        {
            roots.insert(u32::from(*root));
            calls.push((*root, ast.constants().get_str(*name), args.first()));
        }
    }
    let mut known = HashSet::new();
    for (index, node) in ast.nodes().iter().enumerate() {
        match &node.node {
            Node::Id(name, _) if !roots.contains(&(index as u32)) => {
                known.insert(ast.constants().get_str(*name));
            }
            Node::PackedId(Some(name)) => {
                known.insert(ast.constants().get_str(*name));
            }
            // A wildcard import can define anything.
            Node::Import { items, .. } if items.is_empty() => return Ok(()),
            _ => {}
        }
    }
    for (root, name, first) in calls {
        if known.contains(name) {
            continue;
        }
        let problem = if !defined(name) {
            format!("'{name}' is not defined")
        } else if name == "call"
            && let Some(tools) = tools
            && let Some(path) = first.and_then(|arg| literal(&ast, *arg))
            && let Err(problem) = tools.allowed(path, cancelled)
        {
            problem
        } else {
            continue;
        };
        let line = ast.span(ast.node(root).span).start.line + 1;
        return Err(format!(
            "Nothing in this script ran. Line {line}: {problem}."
        ));
    }
    Ok(())
}

fn literal(ast: &Ast, index: AstIndex) -> Option<&str> {
    match &ast.node(index).node {
        Node::Str(text) => match &text.contents {
            StringContents::Literal(text) | StringContents::Raw { constant: text, .. } => {
                Some(ast.constants().get_str(*text))
            }
            StringContents::Interpolated(_) => None,
        },
        _ => None,
    }
}

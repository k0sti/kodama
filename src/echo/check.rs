//! Refuse a script before it runs when a call in it can't work.
//! Koto is dynamic, so this only reports names that appear nowhere else in the
//! script, and tool paths written as plain strings. The rest fails at run time.
use crate::tools::Tools;
use koto::parser::{Ast, AstIndex, ChainNode, Node, Parser, StringContents};
use std::{collections::HashSet, sync::atomic::AtomicBool};

pub(super) fn check(
    script: &str,
    defined: impl Fn(&str, Option<&str>) -> bool,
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
        {
            let name = ast.constants().get_str(*name);
            match &ast.node(*next).node {
                Node::Chain((ChainNode::Call { args, .. }, _)) => {
                    roots.insert(u32::from(*root));
                    calls.push((*root, name, None, args.first()));
                }
                // `kota.read_note {…}`: a tool of a set the host offers.
                Node::Chain((ChainNode::Id(member), Some(call))) if defined(name, None) => {
                    if let Node::Chain((ChainNode::Call { .. }, _)) = &ast.node(*call).node {
                        roots.insert(u32::from(*root));
                        let member = ast.constants().get_str(*member);
                        calls.push((*root, name, Some(member), None));
                    }
                }
                _ => {}
            }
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
    for (root, name, member, first) in calls {
        if known.contains(name) {
            continue;
        }
        let problem = if !defined(name, member) {
            match member {
                Some(member) => format!("'{name}.{member}' is not defined"),
                None => format!("'{name}' is not defined"),
            }
        } else if matches!(name, "call" | "start")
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

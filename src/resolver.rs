//! Module Resolver for Zyra
//!
//! Resolves import paths (e.g., `src::ball`) to actual .zr file paths
//! and loads/parses their content.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{ZyraError, ZyraResult};
use crate::lexer::Lexer;
use crate::parser::ast::*;
use crate::parser::Parser;

/// Module resolver for loading .zr files
pub struct ModuleResolver {
    /// Base directory for resolving imports
    base_dir: PathBuf,
    /// Cache of already loaded modules
    loaded_modules: HashMap<String, Program>,
}

impl ModuleResolver {
    /// Create a new resolver with the given base directory
    pub fn new(base_dir: &Path) -> Self {
        Self {
            base_dir: base_dir.to_path_buf(),
            loaded_modules: HashMap::new(),
        }
    }

    /// Resolve an import path to a file path
    /// Example: ["src", "ball"] -> "src/ball.zr"
    pub fn resolve_path(&self, import_path: &[String]) -> PathBuf {
        let mut path = self.base_dir.clone();
        for segment in import_path {
            path = path.join(segment);
        }
        path.with_extension("zr")
    }

    /// Check if a path is a stdlib import (starts with "std")
    pub fn is_stdlib_import(import_path: &[String]) -> bool {
        import_path.first().map(|s| s == "std").unwrap_or(false)
    }

    /// Load a module from an import path
    pub fn load_module(&mut self, import_path: &[String]) -> ZyraResult<Option<Program>> {
        // Skip stdlib imports - they're handled by the VM
        if Self::is_stdlib_import(import_path) {
            return Ok(None);
        }

        // Create module key
        let module_key = import_path.join("::");

        // Check cache
        if let Some(program) = self.loaded_modules.get(&module_key) {
            return Ok(Some(program.clone()));
        }

        // Resolve to file path
        let file_path = self.resolve_path(import_path);

        // Check if file exists
        if !file_path.exists() {
            return Err(ZyraError::new(
                "ImportError",
                &format!(
                    "Module not found: '{}' (looking for {:?})",
                    module_key, file_path
                ),
                None,
            ));
        }

        // Read file
        let source = fs::read_to_string(&file_path).map_err(|e| {
            ZyraError::new(
                "ImportError",
                &format!("Could not read module '{}': {}", module_key, e),
                None,
            )
        })?;

        // Parse the module
        let file_str = file_path.to_string_lossy().to_string();
        let mut lexer = Lexer::new(&source, &file_str);
        let tokens = lexer.tokenize()?;

        let mut parser = Parser::new(tokens);
        let program = parser.parse()?;

        // Cache the module
        self.loaded_modules.insert(module_key, program.clone());

        Ok(Some(program))
    }

    /// Resolve all imports in a program and merge their statements
    pub fn resolve_imports(&mut self, program: &mut Program) -> ZyraResult<()> {
        let mut imported_statements: Vec<Statement> = Vec::new();
        let mut private_names: HashSet<String> = HashSet::new();

        // Process each import statement
        for stmt in &program.statements {
            if let Statement::Import {
                path,
                items: _,
                span,
            } = stmt
            {
                // Skip stdlib imports
                if Self::is_stdlib_import(path) {
                    continue;
                }

                // Get module name (last part of path)
                let module_name = path.last().cloned().unwrap_or_default();

                // Prevent importing main.zr
                if module_name == "main" {
                    return Err(ZyraError::new(
                        "ImportError",
                        "Cannot import 'main' - it is the entry point and cannot be imported",
                        Some(crate::error::SourceLocation::new(
                            "",
                            span.line,
                            span.column,
                        )),
                    ));
                }

                // Load the module
                if let Some(module_program) = self.load_module(path)? {
                    // Step 1: Collect all top-level names defined in the module
                    let module_names = Self::collect_module_names(&module_program.statements);

                    // Step 2: Process each statement — rewrite internal refs, then namespace-prefix
                    for mut module_stmt in module_program.statements {
                        match &module_stmt {
                            Statement::Import {
                                path: import_path, ..
                            } => {
                                if Self::is_stdlib_import(import_path) {
                                    imported_statements.push(module_stmt);
                                }
                            }
                            // Track non-public items — include them (for internal calls)
                            // but record their qualified name as private
                            Statement::Function {
                                name, is_public, ..
                            }
                            | Statement::Struct {
                                name, is_public, ..
                            }
                            | Statement::Enum {
                                name, is_public, ..
                            } if !*is_public => {
                                // Track the qualified name as private
                                let qualified = format!("{}::{}", module_name, name);
                                private_names.insert(qualified);

                                // Rewrite internal refs and add namespace prefix
                                Self::prefix_internal_refs_in_stmt(
                                    &module_name,
                                    &module_names,
                                    &mut module_stmt,
                                );
                                Self::add_namespace_prefix(&module_name, &mut module_stmt);
                                imported_statements.push(module_stmt);
                            }
                            _ => {
                                // Public item — rewrite internal refs then add namespace prefix
                                Self::prefix_internal_refs_in_stmt(
                                    &module_name,
                                    &module_names,
                                    &mut module_stmt,
                                );
                                Self::add_namespace_prefix(&module_name, &mut module_stmt);
                                imported_statements.push(module_stmt);
                            }
                        }
                    }
                }
            }
        }

        // Step 3: Check the original program for illegal calls to private items
        if !private_names.is_empty() {
            for stmt in &program.statements {
                Self::check_private_access(stmt, &private_names)?;
            }
        }

        // Prepend imported statements to the program
        // (They need to come before the code that uses them)
        let original_statements = std::mem::take(&mut program.statements);
        program.statements = imported_statements;
        program.statements.extend(original_statements);

        Ok(())
    }

    /// Collect all top-level function, struct, and enum names from a module
    fn collect_module_names(statements: &[Statement]) -> HashSet<String> {
        let mut names = HashSet::new();
        for stmt in statements {
            match stmt {
                Statement::Function { name, .. } => {
                    names.insert(name.clone());
                }
                Statement::Struct { name, .. } => {
                    names.insert(name.clone());
                }
                Statement::Enum { name, .. } => {
                    names.insert(name.clone());
                }
                _ => {}
            }
        }
        names
    }

    /// Add namespace prefix to function and struct names (definition only)
    fn add_namespace_prefix(module_name: &str, stmt: &mut Statement) {
        match stmt {
            Statement::Function { name, .. } => {
                *name = format!("{}::{}", module_name, name);
            }
            Statement::Struct { name, .. } => {
                *name = format!("{}::{}", module_name, name);
            }
            Statement::Enum { name, .. } => {
                *name = format!("{}::{}", module_name, name);
            }
            _ => {}
        }
    }

    /// Rewrite internal references inside a statement's body
    /// so that calls to sibling functions use the qualified `module::name`
    fn prefix_internal_refs_in_stmt(
        module_name: &str,
        module_names: &HashSet<String>,
        stmt: &mut Statement,
    ) {
        match stmt {
            Statement::Function { body, .. } => {
                Self::prefix_refs_in_block(module_name, module_names, body);
            }
            Statement::Impl { methods, .. } => {
                for method in methods {
                    Self::prefix_internal_refs_in_stmt(module_name, module_names, method);
                }
            }
            _ => {}
        }
    }

    /// Recursively walk a block and prefix internal references
    fn prefix_refs_in_block(module_name: &str, module_names: &HashSet<String>, block: &mut Block) {
        for stmt in &mut block.statements {
            Self::prefix_refs_in_statement(module_name, module_names, stmt);
        }
        if let Some(expr) = &mut block.expression {
            Self::prefix_refs_in_expr(module_name, module_names, expr);
        }
    }

    /// Recursively walk a statement and prefix internal references
    fn prefix_refs_in_statement(
        module_name: &str,
        module_names: &HashSet<String>,
        stmt: &mut Statement,
    ) {
        match stmt {
            Statement::Let { value, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, value);
            }
            Statement::Expression { expr, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, expr);
            }
            Statement::Return { value, .. } => {
                if let Some(expr) = value {
                    Self::prefix_refs_in_expr(module_name, module_names, expr);
                }
            }
            Statement::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                Self::prefix_refs_in_expr(module_name, module_names, condition);
                Self::prefix_refs_in_block(module_name, module_names, then_block);
                if let Some(else_blk) = else_block {
                    Self::prefix_refs_in_block(module_name, module_names, else_blk);
                }
            }
            Statement::While {
                condition, body, ..
            } => {
                Self::prefix_refs_in_expr(module_name, module_names, condition);
                Self::prefix_refs_in_block(module_name, module_names, body);
            }
            Statement::For {
                start, end, body, ..
            } => {
                Self::prefix_refs_in_expr(module_name, module_names, start);
                Self::prefix_refs_in_expr(module_name, module_names, end);
                Self::prefix_refs_in_block(module_name, module_names, body);
            }
            Statement::Block(block) => {
                Self::prefix_refs_in_block(module_name, module_names, block);
            }
            Statement::Function { body, .. } => {
                Self::prefix_refs_in_block(module_name, module_names, body);
            }
            _ => {}
        }
    }

    /// Recursively walk an expression and prefix internal function calls / struct inits
    fn prefix_refs_in_expr(
        module_name: &str,
        module_names: &HashSet<String>,
        expr: &mut Expression,
    ) {
        match expr {
            // Function call: if callee is an identifier matching a module-level name, prefix it
            Expression::Call {
                callee, arguments, ..
            } => {
                if let Expression::Identifier { name, .. } = callee.as_mut() {
                    if module_names.contains(name.as_str()) {
                        *name = format!("{}::{}", module_name, name);
                    }
                }
                // Also recurse into callee (for chained calls) and arguments
                Self::prefix_refs_in_expr(module_name, module_names, callee);
                for arg in arguments {
                    Self::prefix_refs_in_expr(module_name, module_names, arg);
                }
            }
            // Struct instantiation: StructName { ... }
            Expression::StructInit { name, fields, .. } => {
                if module_names.contains(name.as_str()) {
                    *name = format!("{}::{}", module_name, name);
                }
                for (_, field_expr) in fields {
                    Self::prefix_refs_in_expr(module_name, module_names, field_expr);
                }
            }
            // Enum variant: EnumName::Variant
            Expression::EnumVariant {
                enum_name, data, ..
            } => {
                if module_names.contains(enum_name.as_str()) {
                    *enum_name = format!("{}::{}", module_name, enum_name);
                }
                if let Some(d) = data {
                    Self::prefix_refs_in_expr(module_name, module_names, d);
                }
            }
            // Binary, Unary, Assignment — recurse
            Expression::Binary { left, right, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, left);
                Self::prefix_refs_in_expr(module_name, module_names, right);
            }
            Expression::Unary { operand, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, operand);
            }
            Expression::Assignment { target, value, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, target);
                Self::prefix_refs_in_expr(module_name, module_names, value);
            }
            Expression::FieldAccess { object, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, object);
            }
            Expression::Index { object, index, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, object);
                Self::prefix_refs_in_expr(module_name, module_names, index);
            }
            Expression::List { elements, .. } | Expression::VecLiteral { elements, .. } => {
                for elem in elements {
                    Self::prefix_refs_in_expr(module_name, module_names, elem);
                }
            }
            Expression::Object { fields, .. } => {
                for (_, field_expr) in fields {
                    Self::prefix_refs_in_expr(module_name, module_names, field_expr);
                }
            }
            Expression::Reference { value, .. }
            | Expression::Dereference { value, .. }
            | Expression::Grouped { inner: value, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, value);
            }
            Expression::Range { start, end, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, start);
                Self::prefix_refs_in_expr(module_name, module_names, end);
            }
            Expression::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                Self::prefix_refs_in_expr(module_name, module_names, condition);
                Self::prefix_refs_in_block(module_name, module_names, then_block);
                if let Some(else_blk) = else_block {
                    Self::prefix_refs_in_block(module_name, module_names, else_blk);
                }
            }
            Expression::Match {
                scrutinee, arms, ..
            } => {
                Self::prefix_refs_in_expr(module_name, module_names, scrutinee);
                for arm in arms {
                    Self::prefix_refs_in_expr(module_name, module_names, &mut arm.body);
                    if let Some(guard) = &mut arm.guard {
                        Self::prefix_refs_in_expr(module_name, module_names, guard);
                    }
                }
            }
            Expression::Cast { expr, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, expr);
            }
            Expression::Closure { body, .. } => {
                Self::prefix_refs_in_expr(module_name, module_names, body);
            }
            // Literals and identifiers (non-call context) — no rewrite needed
            _ => {}
        }
    }

    /// Check a statement for illegal access to private module items
    fn check_private_access(stmt: &Statement, private_names: &HashSet<String>) -> ZyraResult<()> {
        match stmt {
            Statement::Import { .. } => Ok(()),
            Statement::Let { value, .. } => Self::check_private_access_expr(value, private_names),
            Statement::Expression { expr, .. } => {
                Self::check_private_access_expr(expr, private_names)
            }
            Statement::Return { value, .. } => {
                if let Some(expr) = value {
                    Self::check_private_access_expr(expr, private_names)?;
                }
                Ok(())
            }
            Statement::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                Self::check_private_access_expr(condition, private_names)?;
                for s in &then_block.statements {
                    Self::check_private_access(s, private_names)?;
                }
                if let Some(else_blk) = else_block {
                    for s in &else_blk.statements {
                        Self::check_private_access(s, private_names)?;
                    }
                }
                Ok(())
            }
            Statement::While {
                condition, body, ..
            } => {
                Self::check_private_access_expr(condition, private_names)?;
                for s in &body.statements {
                    Self::check_private_access(s, private_names)?;
                }
                Ok(())
            }
            Statement::For {
                start, end, body, ..
            } => {
                Self::check_private_access_expr(start, private_names)?;
                Self::check_private_access_expr(end, private_names)?;
                for s in &body.statements {
                    Self::check_private_access(s, private_names)?;
                }
                Ok(())
            }
            Statement::Block(block) => {
                for s in &block.statements {
                    Self::check_private_access(s, private_names)?;
                }
                Ok(())
            }
            Statement::Function { body, .. } => {
                for s in &body.statements {
                    Self::check_private_access(s, private_names)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Check an expression for illegal access to private module items
    fn check_private_access_expr(
        expr: &Expression,
        private_names: &HashSet<String>,
    ) -> ZyraResult<()> {
        match expr {
            // Function call: check if callee is a private name
            Expression::Call {
                callee, arguments, ..
            } => {
                if let Expression::Identifier { name, span, .. } = callee.as_ref() {
                    if private_names.contains(name.as_str()) {
                        return Err(ZyraError::new(
                            "VisibilityError",
                            &format!(
                                "Cannot access private function '{}' — it is not marked as 'public'",
                                name
                            ),
                            Some(crate::error::SourceLocation::new("", span.line, span.column)),
                        ));
                    }
                }
                Self::check_private_access_expr(callee, private_names)?;
                for arg in arguments {
                    Self::check_private_access_expr(arg, private_names)?;
                }
                Ok(())
            }
            // Identifier reference: check if it's a private name
            Expression::Identifier { name, span, .. } => {
                if private_names.contains(name.as_str()) {
                    return Err(ZyraError::new(
                        "VisibilityError",
                        &format!(
                            "Cannot access private item '{}' — it is not marked as 'public'",
                            name
                        ),
                        Some(crate::error::SourceLocation::new(
                            "",
                            span.line,
                            span.column,
                        )),
                    ));
                }
                Ok(())
            }
            // Struct instantiation
            Expression::StructInit {
                name, fields, span, ..
            } => {
                if private_names.contains(name.as_str()) {
                    return Err(ZyraError::new(
                        "VisibilityError",
                        &format!(
                            "Cannot access private struct '{}' — it is not marked as 'public'",
                            name
                        ),
                        Some(crate::error::SourceLocation::new(
                            "",
                            span.line,
                            span.column,
                        )),
                    ));
                }
                for (_, field_expr) in fields {
                    Self::check_private_access_expr(field_expr, private_names)?;
                }
                Ok(())
            }
            // Recurse into sub-expressions
            Expression::Binary { left, right, .. } => {
                Self::check_private_access_expr(left, private_names)?;
                Self::check_private_access_expr(right, private_names)
            }
            Expression::Unary { operand, .. } => {
                Self::check_private_access_expr(operand, private_names)
            }
            Expression::Assignment { target, value, .. } => {
                Self::check_private_access_expr(target, private_names)?;
                Self::check_private_access_expr(value, private_names)
            }
            Expression::FieldAccess { object, .. } => {
                Self::check_private_access_expr(object, private_names)
            }
            Expression::Index { object, index, .. } => {
                Self::check_private_access_expr(object, private_names)?;
                Self::check_private_access_expr(index, private_names)
            }
            Expression::List { elements, .. } | Expression::VecLiteral { elements, .. } => {
                for elem in elements {
                    Self::check_private_access_expr(elem, private_names)?;
                }
                Ok(())
            }
            Expression::Reference { value, .. }
            | Expression::Dereference { value, .. }
            | Expression::Grouped { inner: value, .. } => {
                Self::check_private_access_expr(value, private_names)
            }
            Expression::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                Self::check_private_access_expr(condition, private_names)?;
                for s in &then_block.statements {
                    Self::check_private_access(s, private_names)?;
                }
                if let Some(else_blk) = else_block {
                    for s in &else_blk.statements {
                        Self::check_private_access(s, private_names)?;
                    }
                }
                Ok(())
            }
            Expression::Match {
                scrutinee, arms, ..
            } => {
                Self::check_private_access_expr(scrutinee, private_names)?;
                for arm in arms {
                    Self::check_private_access_expr(&arm.body, private_names)?;
                }
                Ok(())
            }
            Expression::Cast { expr, .. } => Self::check_private_access_expr(expr, private_names),
            Expression::Closure { body, .. } => {
                Self::check_private_access_expr(body, private_names)
            }
            Expression::TypeOf { expr, .. } => Self::check_private_access_expr(expr, private_names),
            _ => Ok(()),
        }
    }
}

# AGENTS.md - Development Guide for DBCrust

This file provides guidance for agentic coding tools working with the DBCrust codebase.

## Build/Lint/Test Commands

`mise.toml` uses the project-scoped Mr Boxington Cargo wrapper and requires mise 2026.8.16+. Run `mise install` first and run Cargo through mise — `mise run <task>` or `mise exec -- cargo …` — so non-interactive agents also use the shared Rust build cache; a bare `~/.cargo/bin/cargo` bypasses it. If mise isn't installed, use the committed wrapper `./bin/mise` the same way (`./bin/mise run test`). Use `mbx doctor` to diagnose cache setup; `mise run cache:stats` / `mise run cache:gc` inspect and trim the cache.

### Core Build Commands
```bash
# Install pinned development tools
mise install

# Build the project (development)
mise run build:dev

# Build optimized release version
mise run build

# Slim build (standard preset: PostgreSQL, MySQL, SQLite) and the feature matrix
mise run build:slim
mise run check:features

# Desktop app (Rune, see gui/ARCHITECTURE.md): run / release build / tests / lint
mise run gui:dev
mise run gui:build
mise run gui:test       # dbcrust-gui-core + dbcrust-gui end-to-end tests (headless: no GPU, no display)
mise run gui:lint       # clippy -D warnings on both GUI crates
mise run gui:screenshots  # docs screenshots from headless scenes (needs Vulkan/Metal; lavapipe works)
# gui/ is its own Cargo workspace: use these tasks or `--manifest-path gui/Cargo.toml`

# Build Python package (development)
mise run py:dev

# Build Python wheel
mise run py:build

# Install Python package
pip install -e ./python
```

### Testing Commands
```bash
# Run all tests
mise run test

# Run tests with output
cargo test -- --nocapture

# Run specific test
cargo test test_name

# Run tests for specific module
cargo test --lib module_name

# Run Python interface tests (pure-Python Django toolkit suite)
mise run py:test
```

### Linting and Formatting
```bash
# Format code
mise run fmt

# Lint with clippy (critical issues only)
mise run lint

# Run the standard validation suite
mise run check

# Git hooks are managed by hk (config: hk.pkl)
hk check --all
```

## Code Style Guidelines

### General Principles
- **Modular Design**: Single responsibility per module
- **Async/Await**: Use throughout for database operations
- **Error Handling**: Use `thiserror` for custom error types with user-friendly messages
- **User Interaction**: MANDATORY - Use `inquire` crate for ALL user prompts (Select, Confirm, Text, MultiSelect)
- **NEVER** use manual stdin/stdout prompting or `println!` for interactive input

### Naming Conventions
- **Structs/Enums**: PascalCase (e.g., `Database`, `Command`, `Config`)
- **Functions/Methods**: snake_case (e.g., `connect_to_database`, `parse_command`)
- **Variables**: snake_case (e.g., `connection_url`, `config_path`)
- **Constants**: SCREAMING_SNAKE_CASE (e.g., `DEFAULT_TIMEOUT`)
- **Modules**: snake_case (e.g., `database`, `commands`, `config`)

### Imports and Dependencies
- Group imports: std, external crates, local modules
- Use explicit imports, avoid glob imports (`use::*`)
- Keep dependency features minimal and explicit
- **CRITICAL**: Never remove the `strum` crate dependency (essential for enum iteration)

### Type Safety and Enums
- **Enum-Based Commands**: Use `Command` enum with strum for automatic iteration
- **NEVER** use hardcoded Vec/arrays for command lists - always derive from enums
- Use `#[derive(Debug, Clone, PartialEq, EnumIter)]` for command enums
- Implement consistent patterns: `command()`, `description()`, `category()` methods

### Configuration Management
- Use `serde` with `#[serde(default)]` for backward compatibility
- **Dedicated Storage Pattern**: Separate user data from app settings
  - Main config: `~/.config/dbcrust/config.toml` (settings only)
  - Sessions: `~/.config/dbcrust/sessions.toml`
  - Recent connections: `~/.config/dbcrust/recent.toml`
  - Named queries: `~/.config/dbcrust/named_queries.toml`
- Update `save_with_documentation()` method when adding new config fields

### Testing Patterns
- Use `rstest` for parameterized tests
- Test isolation: Use temporary directories (`/tmp/dbcrust_test_{pid}/`)
- All Rust tests live inline in `#[cfg(test)]` modules (there is no `tests/` directory)
- DB-gated integration tests exist for PostgreSQL only (skip unless `DATABASE_URL` is set)
- Test database operations with mock/test databases
- **NEVER** use `cargo run` for testing

### Async Patterns
- Use `Arc<TokioMutex<T>>` for thread-safe shared state
- Proper error propagation with `?` operator
- Handle PostgreSQL-specific types in formatting layer
- Graceful error handling with user-friendly messages

### Security and Best Practices
- Never expose or log secrets/passwords
- Use proper encryption for sensitive data storage
- Validate all user inputs
- Follow principle of least privilege
- Use `tracing` for structured logging with appropriate levels

### Documentation
- Add rustdoc comments for all public APIs
- Update CLAUDE.md for new features and usage examples
- Update `docs/` directory for user-facing changes
- Include configuration examples and CLI usage patterns

## Development Workflow

### Feature Implementation Pattern
1. **Planning**: Define requirements, identify modules, design data structures
2. **Implementation**: Core logic → CLI integration → backslash commands
3. **Testing**: Unit tests → integration tests → edge cases
4. **Documentation**: Code docs → user docs → examples
5. **Validation**: `mise run test` → `mise run build:dev` → `mise run lint`

### Critical Patterns to Follow
- **Enum/Traits for Lists**: Never use hardcoded arrays for commands/categories
- **Inquire for Interaction**: All user prompts must use `inquire` crate
- **Dedicated Storage**: Separate concerns with dedicated files
- **Test Isolation**: Use temporary directories, never pollute real config
- **Backward Compatibility**: Use `#[serde(default)]` for config changes

### Validation Checklist
- [ ] All tests pass: `mise run test`
- [ ] Code compiles: `mise run build:dev`
- [ ] Linting passes: `mise run lint`
- [ ] Documentation updated
- [ ] Error messages user-friendly
- [ ] Performance impact acceptable
- [ ] Backward compatibility maintained

dev-build:
    docker build . -f dist/Dockerfile -t rxh:dev

# Run the dev image with its configuration on a volume, kept across `docker rm`.
dev: dev-build
    docker run -d -p 8081:81 -p 8080:80 -v rxh-data:/var/lib/rxh --name rxh rxh:dev

# Setup code of the first user, from the log of the container.
setup-code:
    docker logs rxh 2>&1 | grep -o 'setup code .*'

# Remove the dev container (the rxh-data volume stays).
rm-dev:
    docker rm -f rxh

# First run without Docker, config in target/first-run, dashboard on https://localhost:8081/dashboard.
first-run:
    mkdir -p target/first-run
    cargo run -p rxh-cli -- run --config target/first-run/rxh.toml --init-admin 0.0.0.0:8081

# The checks every change must pass.
check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

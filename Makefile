.PHONY: build sdist wheel pure_wheel mac_wheel linux_wheel

build: sdist pure_wheel mac_wheel linux_wheel

sdist:
	uv build --sdist

wheel:
	uv build --wheel

pure_wheel:
	uvx hatchling build -t wheel

mac_wheel:
	for python in 3.10 3.11 3.12 3.13 3.14 3.15 3.14t 3.15t; do \
		uv build --wheel --python "$$python" || exit 1; \
	done

linux_wheel:
	for arch in x86_64 aarch64; do \
		case "$$arch" in x86_64) platform=amd64 ;; aarch64) platform=arm64 ;; esac; \
		for image in manylinux_2_34 musllinux_1_2; do \
			docker run --rm --platform "linux/$$platform" -v "$(CURDIR):/work" -w /work \
				"quay.io/pypa/$${image}_$$arch" bash scripts/make-wheels.sh || exit 1; \
		done; \
	done

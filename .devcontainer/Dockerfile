FROM registry.fedoraproject.org/fedora:45

ENV LANG=C.UTF-8
ENV LC_ALL=C.UTF-8
ENV SHELL=/bin/bash

RUN dnf -y install 'dnf5-command(builddep)' && \
    dnf -y builddep krdp && \
    dnf clean all

RUN dnf -y install \
        ccache \
        clang-tools-extra \
        gdb \
        git \
        ninja-build \
        openssh-clients \
        pipewire-devel \
        sudo && \
    dnf clean all

RUN dnf -y install \
        cargo \
        clang-devel \
        clippy \
        rust \
        rust-analyzer \
        rustfmt && \
    dnf clean all

RUN cargo install --locked --root /usr/local rust-anything

RUN groupadd -g 1000 dev && \
    useradd -m -u 1000 -g dev -s /bin/bash dev && \
    echo "dev ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/dev && \
    chmod 0440 /etc/sudoers.d/dev

USER dev

FROM registry.fedoraproject.org/fedora:45

ENV LANG=C.UTF-8
ENV LC_ALL=C.UTF-8
ENV SHELL=/bin/bash

RUN dnf -y install \
        cargo \
        clang-devel \
        clippy \
        gcc-c++ \
        git \
        libva-devel \
        make \
        nasm \
        openssh-clients \
        pam-devel \
        pipewire-devel \
        pkgconf-pkg-config \
        rust \
        rust-analyzer \
        rustfmt \
        sudo \
        zlib-ng-compat-devel && \
    dnf clean all

RUN groupadd -g 1000 dev && \
    useradd -m -u 1000 -g dev -s /bin/bash dev && \
    echo "dev ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/dev && \
    chmod 0440 /etc/sudoers.d/dev

USER dev

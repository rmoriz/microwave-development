require 'rubygems'
require 'mixlib/shellout'

# Version, marker and package questions the server and backup resources share.
# Everything that shells out is isolated here so ChefSpec can stub it.
module Microwave
  module Upgrade
    PACKAGE = 'microwave-server'.freeze
    ARCHES = {
      'x86_64' => 'amd64',
      'aarch64' => 'arm64',
      'arm64' => 'arm64',
    }.freeze

    module_function

    # The installed Debian package version, or '' when the package is absent.
    def installed_version(name = PACKAGE)
      command = Mixlib::ShellOut.new('dpkg-query', '-W', '-f=${Version}', name)
      command.run_command
      command.exitstatus.zero? ? command.stdout.strip : ''
    rescue Errno::ENOENT
      ''
    end

    # `microwave-server_0.8.0_amd64.deb` => `0.8.0`.
    def version_from_asset(asset)
      match = asset.to_s.match(/\A#{Regexp.escape(PACKAGE)}_(.+)_(?:amd64|arm64)\.deb\z/)
      match && match[1]
    end

    def deb_arch(machine)
      ARCHES.fetch(machine.to_s) do
        raise "release has no build for machine #{machine}"
      end
    end

    def downgrade?(desired, installed)
      return false if desired.to_s.empty? || installed.to_s.empty?

      Gem::Version.new(normalize(desired)) < Gem::Version.new(normalize(installed))
    rescue ArgumentError
      false
    end

    # What an existing marker demands of an install:
    #   :rollback_required  an upgrade failed; only the rollback clears it
    #   :rollback_active    a rollback to another version is in effect
    #   :clear_active       the container is on the declared version; drop the marker
    def marker_state(backup_dir, desired_version, installed_version)
      required = read_marker(::File.join(backup_dir, 'ROLLBACK_REQUIRED'))
      active = read_marker(::File.join(backup_dir, 'ROLLBACK_ACTIVE'))

      return :rollback_required unless required.empty?
      return :rollback_active if !active.empty? && normalize(active) != normalize(desired_version)
      return :clear_active if !active.empty? && normalize(installed_version) == normalize(desired_version)

      :none
    end

    def read_marker(path)
      ::File.exist?(path) ? ::File.read(path).strip : ''
    end

    # Debian revisions (`0.8.0-1`) compare as `0.8.0` for the release tags the
    # cookbook deals in; the raw value is kept for filenames and metadata.
    def normalize(version)
      version.to_s.split('-', 2).first
    end

    def filename_version(version)
      (version.to_s.empty? ? 'manual' : version).gsub(/[^0-9A-Za-z._-]/, '_')
    end
  end
end
